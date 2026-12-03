//! Lockout, return to service and maintenance from telemetry, against a real PostgreSQL
//! (`FERRUM_ASSETS_OPS_TEST_DATABASE_URL`; reset first).

use chrono::Utc;
use ferrum_kernel::query::parse_filters;
use ferrum_kernel::tenant::NewTenant;
use ferrum_kernel::{Ctx, Db, DbConfig, Doc, Error, HookRegistry, Kernel, KernelSettings, ListQuery, SiteRequest};
use ferrum_meta::Catalog;
use ferrum_ops::commands::{self, NewCommand};
use ferrum_ops::contract::telemetry::{Class, Measurement, Quality};
use ferrum_ops::contract::{Lifecycle, sign::Enroll};
use ferrum_ops::{devices, identity, telemetry};
use serde_json::{Map, Value, json};
use std::sync::Arc;
use uuid::Uuid;

fn obj(v: Value) -> Doc {
    v.as_object().cloned().unwrap()
}

fn uid(d: &Doc) -> Uuid {
    d["id"].as_str().unwrap().parse().unwrap()
}

async fn post(k: &Arc<Kernel>, ctx: &Ctx, path: &str, body: Value) -> Result<Value, Error> {
    let site = k.hooks.site("assets_ops").unwrap().clone();
    let req = SiteRequest {
        tenant: ctx.tenant,
        user: Some(ctx.clone()),
        method: "POST".into(),
        path: path.into(),
        query: Map::new(),
        headers: Map::new(),
        body: body.to_string().into_bytes(),
        client_ip: "::1".into(),
    };
    site.handle(k, req).await.map(|r| serde_json::from_slice(&r.body).unwrap())
}

#[test]
fn equipment_goes_out_of_service_and_comes_back_on_purpose() {
    let rt = tokio::runtime::Builder::new_multi_thread().enable_all().thread_stack_size(32 << 20).build().unwrap();
    rt.block_on(async { tokio::spawn(scenario()).await.unwrap() });
}

fn key(seed: Uuid) -> String {
    let mut bytes = [0u8; 32];
    bytes[..16].copy_from_slice(seed.as_bytes());
    ed25519_dalek::SigningKey::from_bytes(&bytes).verifying_key().to_bytes().iter().map(|b| format!("{b:02x}")).collect()
}

async fn scenario() {
    let url = std::env::var("FERRUM_ASSETS_OPS_TEST_DATABASE_URL").unwrap_or_else(|_| "postgres://ferrum:ferrum@localhost:5432/ferrum_assets_ops_test".into());
    let db = Db::connect(DbConfig { url: url.clone(), max_connections: 10, ..Default::default() }).await.expect("connect");
    sqlx::raw_sql("drop schema if exists vault cascade; drop schema if exists public cascade; create schema public;").execute(&db.pool).await.expect("reset");
    // The vault, opened as a server opens it (its credential slot, from the address's password), once migrated.
    let opener = ferrum_kernel::vault::Opener {
        database_url: url,
        file: "/nonexistent/root.key".into(),
        kdf: ferrum_kernel::vault::Kdf { m_kib: 64, t: 1, p: 1 },
        ..Default::default()
    };
    ferrum_kernel::vault::open(&db, opener, false).await.expect("the vault");
    let mut packages = ferrum_domain::packages().unwrap();
    packages.extend(ferrum_app_erp::packages().unwrap());
    packages.extend(ferrum_ops::packages().unwrap());
    packages.extend(ferrum_app_assets::packages().unwrap());
    let mut hooks = HookRegistry::default();
    ferrum_domain::register(&mut hooks);
    hooks.app("erp", &[], ferrum_app_erp::register);
    ferrum_ops::register(&mut hooks);
    // As the server registers it, with its own vault handle; the packages it owns are what its `uses` of ERP's
    // operations are judged by.
    hooks.app("assets", &[], ferrum_app_assets::register);
    hooks.own("assets", &["assets".to_string(), "assets_ops".to_string(), "assets_us".to_string()]);
    let catalog = Catalog::from_packages(packages).unwrap();
    assert_eq!(catalog.links_out_of_reach("assets_ops"), Vec::<String>::new(), "whoever fills in a link can look up what it points at");
    let k = Kernel::boot(db, catalog, hooks, KernelSettings::default(), None).await.expect("boot");
    ferrum_domain::maintenance(&k).await.unwrap();
    let tenant = k
        .create_tenant(NewTenant {
            slug: "mill".into(),
            name: "Mill Co".into(),
            admin_email: "admin@mill.test".into(),
            admin_password: "Correct-Horse-9".into(),
            admin_name: None,
            packages: vec!["assets_ops".into()],
            settings: Some(json!({"fiscal_year_start_month": 4})),
        })
        .await
        .expect("tenant");
    let session = k.login("mill", "admin@mill.test", "Correct-Horse-9").await.unwrap();
    let admin = k.load_ctx(tenant, session.user, Some(session.token_version), "it".into()).await.unwrap();
    // Sending work to a machine takes the dispatch role, of an administrator too.
    k.set_user_roles(&admin, session.user, &["Ops Dispatcher".to_string()]).await.unwrap();
    let admin = k.load_ctx(tenant, session.user, None, "it".into()).await.unwrap();
    let person = async |email: &str, roles: &[&str]| {
        let id =
            k.create_user(&admin, email, "Someone", Some("Correct-Horse-9"), &roles.iter().map(|r| r.to_string()).collect::<Vec<_>>(), false).await.unwrap();
        k.load_ctx(tenant, id, None, "it".into()).await.unwrap()
    };
    let site = uid(&k.insert(&admin, "Site", obj(json!({"site_name": "Mill", "site_code": "mill"}))).await.unwrap());
    let device = async |code: &str, kind: &str, ops: Value| {
        let id = uid(&k
            .insert(&admin, "Device", obj(json!({"device_name": code, "device_code": code, "kind": kind, "site": site, "operations": ops})))
            .await
            .unwrap());
        devices::set_lifecycle(&k, &admin, id, Lifecycle::Claimed, "ours").await.unwrap();
        let (code, _) = identity::new_enrollment(&k, &admin, id).await.unwrap();
        identity::enroll(&k, tenant, &Enroll { code, public_key: key(id) }).await.unwrap();
        devices::set_lifecycle(&k, &admin, id, Lifecycle::Commissioned, "checked").await.unwrap();
        devices::set_lifecycle(&k, &admin, id, Lifecycle::Active, "in service").await.unwrap();
        id
    };
    device("GW", "Gateway", json!([])).await;
    let press = device("PRESS", "Machine", json!([{"operation": "machine.start_job"}])).await;
    let sends = async || {
        let mut tx = k.db.tenant_tx(tenant).await.unwrap();
        let r = commands::issue(
            &mut tx,
            &admin,
            NewCommand {
                target: press,
                operation: "machine.start_job".into(),
                schema_version: 1,
                payload: json!({"job": 1}),
                expires_in_secs: 60,
                ..Default::default()
            },
        )
        .await;
        if r.is_ok() {
            tx.commit().await.unwrap();
        }
        r
    };
    assert!(sends().await.is_ok());

    let tech = person("tech@mill.test", &["Maintenance Technician"]).await;
    let authority = person("auth@mill.test", &["Return to Service Authority"]).await;

    // ───── out of service: nothing can be sent ─────
    let request = uid(&k.insert(&tech, "MaintenanceRequest", obj(json!({"title": "Bearing noise", "device": press}))).await.unwrap());
    let locked =
        post(&k, &tech, "/lockouts", json!({"device": press, "reason": "Bearing replacement", "permit": "P-41", "request": request})).await.expect("locked");
    let lockout: Uuid = locked["id"].as_str().unwrap().parse().unwrap();
    assert!(sends().await.is_err(), "while it is locked out, no work reaches it");
    assert!(post(&k, &tech, "/lockouts", json!({"device": press, "reason": "Again"})).await.is_err(), "one at a time here");

    // ───── finishing the work restarts nothing ─────
    assert!(post(&k, &authority, &format!("/lockouts/{lockout}/return"), json!({"note": "Guards back on"})).await.is_err(), "the work is not recorded as done");
    assert!(post(&k, &tech, &format!("/requests/{request}/repaired"), json!({"work_done": " "})).await.is_err());
    post(&k, &tech, &format!("/requests/{request}/repaired"), json!({"work_done": "Replaced the bearing", "root_cause": "Lubrication"}))
        .await
        .expect("repaired");
    assert!(sends().await.is_err(), "repaired is not returned to service");
    assert!(
        matches!(post(&k, &tech, &format!("/lockouts/{lockout}/return"), json!({"note": "done"})).await, Err(Error::Forbidden(_))),
        "a technician does not return it"
    );
    // Not who locked it out, even holding both roles.
    let both = person("both@mill.test", &["Maintenance Technician", "Return to Service Authority"]).await;
    let lathe = device("LATHE", "Machine", json!([])).await;
    let second = post(&k, &both, "/lockouts", json!({"device": lathe, "reason": "Blade change"})).await.expect("locked by them");
    let second: Uuid = second["id"].as_str().unwrap().parse().unwrap();
    let own = post(&k, &both, &format!("/lockouts/{second}/return"), json!({"note": "Checked it myself"})).await;
    assert!(matches!(own, Err(Error::Forbidden(ref m)) if m.contains("someone other than")), "{own:?}");
    assert!(post(&k, &authority, &format!("/lockouts/{lockout}/return"), json!({"note": " "})).await.is_err(), "say what you checked");
    post(&k, &authority, &format!("/lockouts/{lockout}/return"), json!({"note": "Guards on, test run clean"})).await.expect("returned");
    assert!(sends().await.is_ok(), "now it can run");
    // Locking out and recording a repair take a maintenance role: a person who may return equipment to service may not.
    let reader = &authority;
    assert!(matches!(post(&k, reader, "/lockouts", json!({"device": press, "reason": "Not theirs"})).await, Err(Error::Forbidden(_))), "no lockout by them");
    assert!(
        matches!(post(&k, reader, &format!("/requests/{request}/repaired"), json!({"work_done": "Not theirs"})).await, Err(Error::Forbidden(_))),
        "no repair recorded by them"
    );
    assert!(sends().await.is_ok(), "nothing changed");

    // ───── meters and conditions ─────
    let meter = uid(&k
        .insert(
            &admin,
            "AssetMeter",
            obj(json!({"meter_name": "Press hours", "device": press, "metric": "run.hours", "service_every": 100, "next_service_at": 100})),
        )
        .await
        .unwrap());
    let rule = uid(&k
        .insert(
            &admin,
            "ConditionRule",
            obj(json!({"rule_name": "Vibration high", "device": press, "metric": "vibration.rms", "above": 7, "sustained_minutes": 2})),
        )
        .await
        .unwrap());
    let boot = Uuid::now_v7();
    let mut seq = 0;
    let mut feed = async |metric: &str, value: f64, minutes_ago: i64| {
        seq += 1;
        telemetry::ensure_partitions(&k, Utc::now()).await.unwrap();
        let mut tx = k.db.tenant_tx(tenant).await.unwrap();
        let m = Measurement {
            device_id: press,
            metric: metric.into(),
            value,
            unit: None,
            source_time: Utc::now() - chrono::Duration::minutes(minutes_ago),
            boot,
            seq,
            quality: Quality::Good,
            class: Class::Sample,
        };
        telemetry::ingest(&mut tx, tenant, site, vec![m], Utc::now()).await.unwrap();
        tx.commit().await.unwrap();
    };
    feed("run.hours", 99.0, 0).await;
    ferrum_app_assets::ops::watch(&k, tenant).await.unwrap();
    let count = async |source: &str| {
        k.list(&admin, "MaintenanceRequest", &ListQuery { filters: parse_filters(&json!({"source": source})).unwrap(), ..Default::default() })
            .await
            .unwrap()
            .rows
            .len()
    };
    assert_eq!(count("Meter").await, 0, "not due yet");
    feed("run.hours", 101.0, 0).await;
    ferrum_app_assets::ops::watch(&k, tenant).await.unwrap();
    ferrum_app_assets::ops::watch(&k, tenant).await.unwrap();
    assert_eq!(count("Meter").await, 1, "due, once");
    assert_eq!(k.get(&admin, "AssetMeter", meter, false).await.unwrap()["next_service_at"], json!("200"), "and the next service moves on");

    feed("vibration.rms", 9.0, 0).await;
    ferrum_app_assets::ops::watch(&k, tenant).await.unwrap();
    assert_eq!(count("Condition").await, 0, "one high minute is not sustained");
    feed("vibration.rms", 9.0, 1).await;
    feed("vibration.rms", 9.0, 2).await;
    ferrum_app_assets::ops::watch(&k, tenant).await.unwrap();
    ferrum_app_assets::ops::watch(&k, tenant).await.unwrap();
    assert_eq!(count("Condition").await, 1, "sustained, once, while it is open");
    let _ = rule;
    a_request_opens_its_repair(&k, &admin, &tech, &authority).await;
}

/// A request for an asset opens its repair: pending for the asset (out of order), the request points
/// at it and is In Progress; once only; not without an asset; not for a person who only reads it.
async fn a_request_opens_its_repair(k: &Arc<Kernel>, admin: &Ctx, tech: &Ctx, reader: &Ctx) {
    let inr = k.list(admin, "Currency", &ListQuery { filters: parse_filters(&json!({"code": "INR"})).unwrap(), ..Default::default() }).await.unwrap().rows;
    let company = uid(&k.insert(admin, "Company", obj(json!({"company_name": "Mill Co", "abbr": "MC", "default_currency": inr[0]["id"]}))).await.unwrap());
    let find = async |entity: &str, filters: Value| {
        k.list(admin, entity, &ListQuery { filters: parse_filters(&filters).unwrap(), ..Default::default() }).await.unwrap().rows.remove(0)
    };
    let plant = find("Account", json!({"account_name": "Plant and Machinery", "company": company.to_string()})).await;
    let category = uid(&k
        .insert(admin, "AssetCategory", obj(json!({"category_name": "Presses", "total_number_of_depreciations": 4, "accounts": [{"company": company.to_string(), "fixed_asset_account": plant["id"]}]})))
        .await
        .unwrap());
    let group = find("ItemGroup", json!({"group_name": "Products"})).await;
    let nos = find("Uom", json!({"uom_name": "Nos"})).await;
    let item = uid(&k
        .insert(
            admin,
            "Item",
            obj(json!({"item_code": "PRESS", "item_name": "press", "item_group": group["id"], "stock_uom": nos["id"], "is_stock_item": false, "fa_is_fixed_asset": true,
                       "fa_asset_category": category.to_string()})),
        )
        .await
        .unwrap());
    let location = uid(&k.insert(admin, "Location", obj(json!({"location_name": "Floor"}))).await.unwrap());
    let asset = uid(&k
        .insert(
            admin,
            "Asset",
            obj(json!({"asset_name": "Press", "item": item.to_string(), "asset_category": category.to_string(), "company": company.to_string(), "location": location.to_string(),
                       "is_existing_asset": true, "calculate_depreciation": false, "purchase_date": "2024-01-01", "gross_purchase_amount": "1000"})),
        )
        .await
        .unwrap());
    k.submit(admin, "Asset", asset, None).await.expect("in service");

    let request = uid(&k.insert(tech, "MaintenanceRequest", obj(json!({"title": "Ram leaks", "asset": asset.to_string()}))).await.unwrap());
    let opened = k.run_action(tech, "MaintenanceRequest", request, "open_repair", json!({})).await.expect("open a repair");
    assert_eq!(opened["status"], json!("In Progress"));
    let req = k.get(admin, "MaintenanceRequest", request, false).await.unwrap();
    let repair: Uuid = req["repair"].as_str().expect("the request points at its repair").parse().unwrap();
    let r = k.get(admin, "AssetRepair", repair, false).await.unwrap();
    assert_eq!((r["asset"].clone(), r["repair_status"].clone(), r["description"].clone()), (json!(asset.to_string()), json!("Pending"), json!("Ram leaks")));
    assert_eq!(k.get(admin, "Asset", asset, false).await.unwrap()["status"], json!("Out of Order"));
    let again = k.run_action(tech, "MaintenanceRequest", request, "open_repair", json!({})).await;
    assert!(again.is_err(), "one repair per request: {again:?}");
    let bare = uid(&k.insert(tech, "MaintenanceRequest", obj(json!({"title": "Odd noise"}))).await.unwrap());
    assert!(k.run_action(tech, "MaintenanceRequest", bare, "open_repair", json!({})).await.is_err(), "no asset, no repair");
    let other = uid(&k.insert(tech, "MaintenanceRequest", obj(json!({"title": "Gauge stuck", "asset": asset.to_string()}))).await.unwrap());
    let read_only = k.run_action(reader, "MaintenanceRequest", other, "open_repair", json!({})).await;
    assert!(matches!(read_only, Err(Error::Forbidden(_))), "{read_only:?}");
    let call = || ferrum_kernel::capability::Invocation::new("assets_ops.maintenance_request.open_repair", json!({"id": other.to_string()})).key("open-1");
    let once = k.invoke(tech, call()).await.expect("through the gate");
    let twice = k.invoke(tech, call()).await.expect("repeat");
    assert!(!once.repeated && twice.repeated);
    let repairs = k
        .list(admin, "AssetRepair", &ListQuery { filters: parse_filters(&json!({"asset": asset.to_string()})).unwrap(), ..Default::default() })
        .await
        .unwrap()
        .rows;
    assert_eq!(repairs.len(), 2, "one for each request");
}
