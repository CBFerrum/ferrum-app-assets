//! The gap-closing slices' scenario against a real PostgreSQL (`FERRUM_ASSETS_GAPS_TEST_DATABASE_URL`,
//! default `postgres://ferrum:ferrum@localhost:5432/ferrum_assets_gaps_test`). The database is reset
//! first. One company, then one section per gap, in order; each section's figures are to the cent.

use ferrum_kernel::capability::Invocation;
use ferrum_kernel::tenant::NewTenant;
use ferrum_kernel::{Ctx, Db, DbConfig, Doc, Error, HookRegistry, Kernel, KernelSettings, ListQuery};
use ferrum_meta::Catalog;
use rust_decimal::Decimal;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::str::FromStr;
use std::sync::Arc;
use uuid::Uuid;

fn obj(v: Value) -> Doc {
    v.as_object().cloned().unwrap()
}

fn dec(v: &Value) -> Decimal {
    match v {
        Value::String(s) => Decimal::from_str(s).unwrap_or_else(|_| panic!("not a decimal: {s}")),
        Value::Number(n) => Decimal::from_str(&n.to_string()).unwrap(),
        Value::Null => Decimal::ZERO,
        other => panic!("not a decimal: {other}"),
    }
}

fn n(s: &str) -> Decimal {
    Decimal::from_str(s).unwrap()
}

fn uid(doc: &Doc) -> Uuid {
    doc["id"].as_str().unwrap().parse().unwrap()
}

fn rows(doc: &Doc, k: &str) -> Vec<Doc> {
    doc[k].as_array().unwrap().iter().map(|r| r.as_object().unwrap().clone()).collect()
}

/// `(date, amount, booked)` of an asset's own schedule (`None`) or a finance book's.
fn plan(doc: &Doc, book: Option<Uuid>) -> Vec<(String, Decimal, bool)> {
    let (table, book) = match book {
        None => ("schedule", None),
        Some(b) => ("book_schedule", Some(json!(b.to_string()))),
    };
    rows(doc, table)
        .iter()
        .filter(|r| book.as_ref().is_none_or(|b| r["finance_book"] == *b))
        .map(|r| (r["schedule_date"].as_str().unwrap().to_string(), dec(&r["depreciation_amount"]), r["booked"] == json!(true)))
        .collect()
}

fn unbooked(doc: &Doc, book: Option<Uuid>) -> Decimal {
    plan(doc, book).iter().filter(|r| !r.2).map(|r| r.1).sum()
}

fn booked(doc: &Doc, book: Option<Uuid>) -> Vec<Decimal> {
    plan(doc, book).iter().filter(|r| r.2).map(|r| r.1).collect()
}

fn validation(e: &Error, needle: &str) -> bool {
    match e {
        Error::Validation(f) => f.iter().any(|x| x.message.contains(needle) || x.field == needle),
        Error::Invalid(m) | Error::Conflict(m) => m.contains(needle),
        _ => false,
    }
}

struct T {
    k: Arc<Kernel>,
    tenant: Uuid,
    admin: Ctx,
}

impl T {
    async fn insert(&self, entity: &str, v: Value) -> Doc {
        self.k.insert(&self.admin, entity, obj(v)).await.unwrap_or_else(|e| panic!("insert {entity}: {e:?}"))
    }
    async fn submit(&self, entity: &str, id: Uuid) -> Doc {
        self.k.submit(&self.admin, entity, id, None).await.unwrap_or_else(|e| panic!("submit {entity}: {e:?}"))
    }
    async fn cancel(&self, entity: &str, id: Uuid) -> Doc {
        self.k.cancel(&self.admin, entity, id, None).await.unwrap_or_else(|e| panic!("cancel {entity}: {e:?}"))
    }
    async fn get(&self, entity: &str, id: Uuid) -> Doc {
        self.k.get(&self.admin, entity, id, false).await.unwrap_or_else(|e| panic!("get {entity}: {e:?}"))
    }
    async fn list(&self, entity: &str, filters: &Value) -> Vec<Doc> {
        let q = ListQuery { filters: ferrum_kernel::query::parse_filters(filters).unwrap(), limit: Some(500), ..Default::default() };
        self.k.list(&self.admin, entity, &q).await.unwrap_or_else(|e| panic!("list {entity}: {e:?}")).rows
    }
    async fn find_one(&self, entity: &str, filters: Value) -> Doc {
        let found = self.list(entity, &filters).await;
        assert_eq!(found.len(), 1, "{entity} {filters}");
        found[0].clone()
    }
    /// Submitted depreciation entries of one asset.
    async fn entries(&self, asset: Uuid) -> i64 {
        let mut tx = self.k.db.tenant_tx(self.tenant).await.unwrap();
        sqlx::query_scalar(
            "select count(*) from e_journal_entry where tenant_id = $1 and entry_type = 'Depreciation' and docstatus = 1 and ext->>'fa_asset' = $2::text",
        )
        .bind(self.tenant)
        .bind(asset)
        .fetch_one(&mut *tx)
        .await
        .unwrap()
    }
    /// Each booked row of the asset's own schedule posts one entry and takes it out of every finance
    /// book that keeps its own (one entry each); each booked row of a book posts one.
    async fn posted_once(&self, asset: Uuid) {
        let doc = self.get("Asset", asset).await;
        let books = rows(&doc, "finance_books").len();
        let own = plan(&doc, None).iter().filter(|r| r.2).count();
        let in_books = rows(&doc, "book_schedule").iter().filter(|r| r["booked"] == json!(true)).count();
        assert_eq!(self.entries(asset).await, (own * (1 + books) + in_books) as i64, "one entry per booked row, never two");
    }
    async fn user(&self, email: &str, role: &str) -> Ctx {
        let id = self.k.create_user(&self.admin, email, email, Some("Correct-Horse-9"), &[role.into()], false).await.expect("user");
        self.k.load_ctx(self.tenant, id, None, "it".into()).await.expect("ctx")
    }
    async fn usage(&self, ctx: &Ctx, asset: Uuid, period_end: &str, units: &str) -> Result<Value, Error> {
        self.k.run_action(ctx, "Asset", asset, "record_usage", json!({"period_end": period_end, "units": units})).await
    }
    async fn upkeep(&self) {
        ferrum_app_assets::maintenance(&self.k, self.tenant).await.expect("asset upkeep");
    }
    /// Each booked row of assets that share rows (one split off another keeps the rows booked before) was booked
    /// by one entry, never two: the entries naming the assets are exactly the entries their rows hold.
    async fn posted_once_together(&self, assets: &[Uuid]) {
        // The rows' entries are read from the tables: `book_entries` is hidden from the record's answer.
        let mut tx = self.k.db.tenant_tx(self.tenant).await.unwrap();
        let held: i64 = sqlx::query_scalar(
            "select count(distinct je) from ( \
               select journal_entry as je from e_asset__schedule where tenant_id = $1 and parent_id = any($2) and booked \
               union all select (e->>'journal_entry')::uuid from e_asset__schedule r, jsonb_array_elements(coalesce(r.book_entries, '[]'::jsonb)) e \
                 where r.tenant_id = $1 and r.parent_id = any($2) and r.booked \
               union all select journal_entry from e_asset__book_schedule where tenant_id = $1 and parent_id = any($2) and booked) x",
        )
        .bind(self.tenant)
        .bind(assets)
        .fetch_one(&mut *tx)
        .await
        .unwrap();
        drop(tx);
        let mut count = 0;
        for a in assets {
            count += self.entries(*a).await;
        }
        assert_eq!(count, held, "one entry per booked row, never two");
    }
    /// Debit minus credit that the entries of `sources` left on `account`.
    async fn gl_for(&self, account: Uuid, sources: &[Uuid]) -> Decimal {
        let mut tx = self.k.db.tenant_tx(self.tenant).await.unwrap();
        sqlx::query_scalar(
            "select coalesce(sum(l.debit - l.credit), 0) from journal_line l join journal_entry e on e.tenant_id = l.tenant_id and e.id = l.entry_id \
             where l.tenant_id = $1 and l.account_id = $2 and e.source_id = any($3)",
        )
        .bind(self.tenant)
        .bind(account)
        .bind(sources)
        .fetch_one(&mut *tx)
        .await
        .unwrap()
    }
    /// Entries a document posted, reversals not counted.
    async fn postings(&self, source: Uuid) -> i64 {
        let mut tx = self.k.db.tenant_tx(self.tenant).await.unwrap();
        sqlx::query_scalar("select count(*) from journal_entry where tenant_id = $1 and source_id = $2 and reversal_of is null")
            .bind(self.tenant)
            .bind(source)
            .fetch_one(&mut *tx)
            .await
            .unwrap()
    }
    /// The trial balance of `company` (in `book` when given) from 2019 to today balances.
    async fn balanced(&self, company: Uuid, book: Option<Uuid>) {
        let mut p: HashMap<String, String> =
            [("company", company.to_string()), ("from_date", "2019-01-01".into()), ("to_date", chrono::Utc::now().date_naive().to_string())]
                .into_iter()
                .map(|(k, v)| (k.to_string(), v))
                .collect();
        if let Some(b) = book {
            p.insert("finance_book".into(), b.to_string());
        }
        let tb = ferrum_domain::reports::run(&self.k, &self.admin, "trial_balance", &p).await.expect("trial balance");
        assert_eq!(tb["meta"]["balanced"], json!(true), "{book:?}: {}", tb["totals"]);
    }
    async fn account(&self, company: Uuid, name: &str) -> Uuid {
        uid(&self.find_one("Account", json!({"account_name": name, "company": company.to_string()})).await)
    }
}

/// The figures that must add up across a split, in one book: cost, accumulated depreciation, net book value, salvage.
fn figures(x: &Doc, book: Option<Uuid>) -> [Decimal; 4] {
    match book {
        None => [dec(&x["total_asset_cost"]), dec(&x["accumulated_depreciation"]), dec(&x["value_after_depreciation"]), dec(&x["salvage_value"])],
        Some(b) => {
            let r = rows(x, "finance_books").into_iter().find(|r| r["finance_book"] == json!(b.to_string())).expect("the book's row");
            let (acc, value) = (dec(&r["accumulated_depreciation"]), dec(&r["value_after_depreciation"]));
            let salvage = if r["salvage_value"].is_null() { dec(&x["salvage_value"]) } else { dec(&r["salvage_value"]) };
            [acc + value, acc, value, salvage]
        }
    }
}

/// A role of the test's own that reads every asset without its location or custodian.
const AUDIT: &str = "package: assets_audit\nversion: 0.1.0\ndepends: [assets]\nroles:\n  - name: Asset Auditor\n    permissions:\n      \
- {entity: Asset, read: true, hide: [location, custodian]}\n      - {entity: AssetCategory, read: true}\n      - {entity: Location, read: true}\n      \
- {entity: FinanceBook, read: true}\n      - {entity: Company, read: true}\n";

struct Setup {
    company: Uuid,
    category: Uuid,
    item: Uuid,
    location: Uuid,
    tax: Uuid,
}

#[test]
fn gaps_end_to_end() {
    // Same runtime shape as the server: unoptimized async hook chains need more than 2 MiB.
    let rt = tokio::runtime::Builder::new_multi_thread().enable_all().thread_stack_size(16 << 20).build().unwrap();
    rt.block_on(async { tokio::spawn(scenario()).await.unwrap() });
}

async fn scenario() {
    let url =
        std::env::var("FERRUM_ASSETS_GAPS_TEST_DATABASE_URL").unwrap_or_else(|_| "postgres://ferrum:ferrum@localhost:5432/ferrum_assets_gaps_test".into());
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
    let mut packages = ferrum_domain::packages().expect("platform packages");
    packages.extend(ferrum_ops::packages().expect("ops"));
    packages.extend(ferrum_app_erp::packages().expect("ERP's packages"));
    packages.extend(ferrum_app_assets::packages().expect("app packages"));
    packages.push(ferrum_meta::catalog::load_package_files(&[("package.yaml".to_string(), AUDIT.to_string())].into()).expect("the test's role"));
    let catalog = Catalog::from_packages(packages).expect("catalog");
    let mut hooks = HookRegistry::default();
    ferrum_domain::register(&mut hooks);
    hooks.app("erp", &[], ferrum_app_erp::register);
    for source in ferrum_app_erp::reports() {
        ferrum_domain::reports::add_source(source);
    }
    // As the server registers it, with its own vault handle; the packages it owns are what its `uses` of ERP's
    // operations are judged by.
    hooks.app("assets", &[], ferrum_app_assets::register);
    hooks.own("assets", &["assets".to_string(), "assets_ops".to_string(), "assets_us".to_string()]);
    for source in ferrum_app_assets::reports() {
        ferrum_domain::reports::add_source(source);
    }
    let k = Kernel::boot(db, catalog, hooks, KernelSettings::default(), None).await.expect("boot");
    ferrum_domain::maintenance(&k).await.expect("partitions");
    let tenant = k
        .create_tenant(NewTenant {
            slug: "acme".into(),
            name: "Acme Industries".into(),
            admin_email: "admin@acme.test".into(),
            admin_password: "Correct-Horse-9".into(),
            admin_name: None,
            packages: vec!["assets".into(), "assets_us".into()],
            settings: Some(json!({"fiscal_year_start_month": 4})),
        })
        .await
        .expect("tenant");
    let session = k.login("acme", "admin@acme.test", "Correct-Horse-9").await.expect("login");
    let admin = k.load_ctx(tenant, session.user, Some(session.token_version), "it".into()).await.expect("ctx");
    let t = T { k: k.clone(), tenant, admin };

    // A company (its asset accounts come with it), its years from 2019, a category, an item, a place.
    let inr = t.find_one("Currency", json!({"code": "INR"})).await;
    let company = uid(&t.insert("Company", json!({"company_name": "Acme Industries", "abbr": "AI", "default_currency": inr["id"]})).await);
    for y in 2019..=2025 {
        if t.list("FiscalYear", &json!({"company": company.to_string(), "start_date": format!("{y}-04-01")})).await.is_empty() {
            t.insert("FiscalYear", json!({"year_name": format!("{y}-{:02}", (y + 1) % 100), "company": company.to_string(), "start_date": format!("{y}-04-01"), "end_date": format!("{}-03-31", y + 1)}))
                .await;
        }
    }
    let furniture = uid(&t.find_one("Account", json!({"account_name": "Furniture and Fixtures", "company": company.to_string()})).await);
    let category = uid(&t
        .insert(
            "AssetCategory",
            json!({"category_name": "Furniture", "total_number_of_depreciations": 6, "accounts": [{"company": company.to_string(), "fixed_asset_account": furniture.to_string()}]}),
        )
        .await);
    let products = t.find_one("ItemGroup", json!({"group_name": "Products"})).await;
    let nos = t.find_one("Uom", json!({"uom_name": "Nos"})).await;
    let item = uid(&t
        .insert(
            "Item",
            json!({"item_code": "DESK", "item_name": "desk", "item_group": products["id"], "stock_uom": nos["id"], "is_stock_item": false,
                   "fa_is_fixed_asset": true, "fa_asset_category": category.to_string()}),
        )
        .await);
    let location = uid(&t.insert("Location", json!({"location_name": "Office"})).await);
    let tax = uid(&t.insert("FinanceBook", json!({"finance_book_name": "Tax"})).await);
    let s = Setup { company, category, item, location, tax };

    a_split_leaves_each_plan_exact(&t, &s).await;
    let mill = a_half_year_book_beside_a_common_one(&t, &s).await;
    a_convention_must_fit_its_periods(&t, &s).await;
    leaving_under_half_year_takes_half_the_year(&t, &s, mill).await;
    sum_of_years_on_an_asset_and_in_a_book(&t, &s).await;
    usage_becomes_depreciation(&t, &s).await;
    let forklift = usage_through_the_gate_repeats_safely(&t, &s).await;
    who_may_record_usage(&t, forklift, mill).await;
    a_revaluation_between_usages_is_carried(&t, &s, forklift).await;
    the_seeded_tables_total_100(&t).await;
    a_tax_book_depreciates_by_a_table(&t, &s).await;
    a_table_changed_later_leaves_a_submitted_asset_alone(&t, &s).await;
    a_table_must_total_100_and_run_without_gaps(&t).await;
    an_asset_user_cannot_make_a_table(&t).await;
    a_table_needs_yearly_periods(&t, &s).await;
    let (chairs, part, shared) = a_split_after_a_repair_and_a_revaluation_adds_up(&t, &s).await;
    a_shared_repair_cannot_be_cancelled(&t, &s, chairs, part, &shared).await;
    let stools = three_of_ten_are_scrapped_in_one_step(&t, &s).await;
    units_are_bounded_and_guarded(&t, stools).await;
    two_of_seven_are_sold_through_one_invoice(&t, &s, stools).await;
    a_split_through_the_gate_repeats_safely(&t, stools).await;
    a_partial_disposal_submitted_twice_posts_once(&t, &s, stools).await;
    let tr = trade(&t, &s).await;
    let lathe = an_asset_moves_between_companies_at_book_value(&t, &s, &tr).await;
    a_finance_book_crosses_with_its_own_value(&t, &s, &tr).await;
    the_register_follows(&t, &s, &tr, lathe).await;
    a_transfer_is_undone_whole(&t, &s, &tr, lathe).await;
    transfers_that_must_be_refused(&t, &s, &tr).await;
    submitting_twice_posts_once(&t, &s, &tr).await;
    three_units_cross_and_seven_stay(&t, &s, &tr).await;
    let by = buying(&t, &s).await;
    let boiler = a_draft_asset_collects_three_invoices(&t, &s, &by).await;
    let (later, plan_before) = an_invoice_adds_cost_to_an_asset_in_service(&t, &s, &by, boiler).await;
    cancelling_the_later_invoice_takes_it_back(&t, &s, boiler, later, &plan_before).await;
    what_is_refused_when_adding(&t, &s, &tr, &by).await;
    two_invoices_at_once(&t, &s, &by, boiler).await;
    let fix = labour_is_costed_exactly(&t, &s, &tr).await;
    a_capitalized_repair_carries_its_labour(&t, &s, fix).await;
    labour_alone_posts_nothing(&t, &s, &tr).await;
    downtime_is_kept(&t, &s, &tr).await;
    erasure_finds_a_technician(&t).await;
    let auditor = auditor(&t).await;
    a_report_refuses_grouping_by_a_field_the_caller_cannot_read(&t, &s, &auditor).await;
    a_report_leaves_out_columns_the_caller_cannot_read(&t, &s, &auditor).await;
    a_report_lists_only_the_assets_the_caller_may_read(&t, &s).await;
    the_ledger_is_reached_through_erps_operations(&t, &s, &tr).await;
    a_posting_erp_refuses_stops_the_submit_with_erps_words(&t, &s, &tr).await;
    a_person_cannot_post_for_assets_directly(&t, &s, &tr).await;
}

/// An asset already in the books, from `json` over the setup's defaults.
fn asset(s: &Setup, extra: Value) -> Value {
    let mut v = json!({"item": s.item.to_string(), "asset_category": s.category.to_string(), "company": s.company.to_string(), "location": s.location.to_string(),
                       "is_existing_asset": true, "depreciation_method": "Straight Line", "frequency_of_depreciation": 12});
    for (k, x) in extra.as_object().unwrap() {
        v[k] = x.clone();
    }
    v
}

/// Three desks for 1,000 over six years: each row divided on its own came to 333.35 for the desk
/// split off (cost 333.33) and 666.65 for the two kept (666.67).
async fn a_split_leaves_each_plan_exact(t: &T, s: &Setup) {
    let desks = t
        .insert(
            "Asset",
            asset(
                s,
                json!({"asset_name": "Desks", "asset_quantity": 3, "purchase_date": "2020-01-01", "gross_purchase_amount": "1000",
                            "total_number_of_depreciations": 6, "start_convention": "Full First Period",
                            "finance_books": [{"finance_book": s.tax.to_string(), "total_number_of_depreciations": 3}]}),
            ),
        )
        .await;
    let desks = uid(&desks);
    t.submit("Asset", desks).await;
    let done = t.k.run_action(&t.admin, "Asset", desks, "split_asset", json!({"split_qty": 1})).await.expect("split");
    let one: Uuid = done["asset"].as_str().unwrap().parse().unwrap();
    let (two, desk) = (t.get("Asset", desks).await, t.get("Asset", one).await);
    assert_eq!((dec(&two["gross_purchase_amount"]), dec(&desk["gross_purchase_amount"])), (n("666.67"), n("333.33")));
    for x in [&two, &desk] {
        assert_eq!(unbooked(x, None), dec(&x["value_after_depreciation"]) - dec(&x["salvage_value"]), "{}: the plan ends at salvage", x["asset_quantity"]);
        assert_eq!(
            unbooked(x, Some(s.tax)),
            dec(&rows(x, "finance_books")[0]["value_after_depreciation"]),
            "{}: and so does the tax book's",
            x["asset_quantity"]
        );
    }
    // The last row of each took the difference; together each date still adds up to the row before.
    assert_eq!(plan(&desk, None).iter().map(|r| r.1).collect::<Vec<_>>(), [n("55.56"), n("55.56"), n("55.56"), n("55.56"), n("55.56"), n("55.53")]);
    assert_eq!(plan(&two, None).iter().map(|r| r.1).collect::<Vec<_>>(), [n("111.11"), n("111.11"), n("111.11"), n("111.11"), n("111.11"), n("111.12")]);
    t.upkeep().await;
    let entries = t.entries(desks).await + t.entries(one).await;
    t.upkeep().await;
    assert_eq!(t.entries(desks).await + t.entries(one).await, entries, "a second upkeep posts nothing");
    for a in [desks, one] {
        let x = t.get("Asset", a).await;
        assert_eq!((x["status"].clone(), dec(&x["value_after_depreciation"])), (json!("Fully Depreciated"), n("0")), "{}", x["asset_quantity"]);
        assert_eq!(dec(&rows(&x, "finance_books")[0]["value_after_depreciation"]), n("0"), "{}: the tax book too", x["asset_quantity"]);
        t.posted_once(a).await;
    }
}

/// A mill of 10,000 from 10 March 2021: monthly by days in the common books, yearly by Half Year in
/// the tax book, whose years end in December.
async fn a_half_year_book_beside_a_common_one(t: &T, s: &Setup) -> Uuid {
    let mill = t
        .insert(
            "Asset",
            asset(
                s,
                json!({"asset_name": "Mill", "purchase_date": "2021-03-10", "gross_purchase_amount": "10000", "total_number_of_depreciations": 60,
                            "frequency_of_depreciation": 1, "start_convention": "Pro-rata by Days",
                            "finance_books": [{"finance_book": s.tax.to_string(), "total_number_of_depreciations": 5, "frequency_of_depreciation": 12,
                                               "start_convention": "Half Year", "depreciation_start_date": "2021-12-31"}]}),
            ),
        )
        .await;
    let tax: Vec<(String, Decimal)> = plan(&mill, Some(s.tax)).into_iter().map(|r| (r.0, r.1)).collect();
    let years: Vec<(String, Decimal)> = [("2021", "1000"), ("2022", "2000"), ("2023", "2000"), ("2024", "2000"), ("2025", "2000"), ("2026", "1000")]
        .iter()
        .map(|(y, a)| (format!("{y}-12-31"), n(a)))
        .collect();
    assert_eq!(tax, years, "half a year first and last");
    let own = plan(&mill, None);
    assert_eq!((own.len(), own[0].0.as_str(), own[60].0.as_str()), (61, "2021-03-31", "2026-03-31"), "by days: the rest of March at the end");
    assert_eq!(own.iter().map(|r| r.1).sum::<Decimal>(), n("10000"));
    let mill = uid(&mill);
    t.submit("Asset", mill).await;
    mill
}

async fn a_convention_must_fit_its_periods(t: &T, s: &Setup) {
    let monthly = asset(
        s,
        json!({"asset_name": "Chair", "purchase_date": "2021-03-10", "gross_purchase_amount": "100", "total_number_of_depreciations": 12,
               "frequency_of_depreciation": 1, "start_convention": "Half Year"}),
    );
    let refused = t.k.insert(&t.admin, "Asset", obj(monthly)).await;
    assert!(matches!(refused, Err(ref e) if validation(e, "start_convention") && validation(e, "whole years")), "{refused:?}");
}

/// The mill is scrapped on the last day of 2023, after the upkeep booked that year in full: the tax
/// book counts half of 2023, not all of it.
async fn leaving_under_half_year_takes_half_the_year(t: &T, s: &Setup, mill: Uuid) {
    t.upkeep().await;
    let before = t.get("Asset", mill).await;
    assert!(plan(&before, Some(s.tax)).iter().any(|r| r.0 == "2023-12-31" && r.1 == n("2000") && r.2), "2023 booked in full");
    t.posted_once(mill).await;
    let scrap = t
        .insert("AssetDisposal", json!({"company": s.company.to_string(), "asset": mill.to_string(), "disposal_type": "Scrap", "disposal_date": "2023-12-31"}))
        .await;
    t.submit("AssetDisposal", uid(&scrap)).await;
    let gone = t.get("Asset", mill).await;
    let tax = plan(&gone, Some(s.tax));
    assert_eq!(booked(&gone, Some(s.tax)), [n("1000"), n("2000"), n("1000")], "{tax:?}");
    assert_eq!(tax.len(), 3, "nothing left to plan: {tax:?}");
    let last = rows(&gone, "book_schedule").into_iter().find(|r| r["disposal"] == json!(scrap["id"])).expect("the disposal's row");
    assert_eq!((last["schedule_date"].as_str(), dec(&last["depreciation_amount"])), (Some("2023-12-31"), n("1000")));
    assert!(plan(&gone, None).iter().all(|r| r.2 && r.0.as_str() <= "2023-12-31"), "the common books stop at the end of December");
    assert_eq!(gone["status"], json!("Scrapped"));
    t.posted_once(mill).await;
    t.upkeep().await;
    t.posted_once(mill).await;
    // Undone: the plan is back as it was, to be booked again.
    t.cancel("AssetDisposal", uid(&scrap)).await;
    let back = t.get("Asset", mill).await;
    let dates = |x: &Doc, b: Option<Uuid>| plan(x, b).into_iter().map(|r| (r.0, r.1)).collect::<Vec<_>>();
    assert_eq!(dates(&back, Some(s.tax)), dates(&before, Some(s.tax)));
    assert_eq!(dates(&back, None), dates(&before, None));
    t.posted_once(mill).await;
    let p: HashMap<String, String> =
        [("company", s.company.to_string()), ("from_date", "2019-01-01".into()), ("to_date", chrono::Utc::now().date_naive().to_string())]
            .into_iter()
            .map(|(k, v)| (k.to_string(), v))
            .collect();
    let tb = ferrum_domain::reports::run(&t.k, &t.admin, "trial_balance", &p).await.expect("trial balance");
    assert_eq!(tb["meta"]["balanced"], json!(true), "{}", tb["totals"]);
}

fn amounts(doc: &Doc, book: Option<Uuid>) -> Vec<Decimal> {
    plan(doc, book).into_iter().map(|r| r.1).collect()
}

async fn sum_of_years_on_an_asset_and_in_a_book(t: &T, s: &Setup) {
    let syd = |extra: Value| {
        let mut v = asset(
            s,
            json!({"asset_name": "Press", "purchase_date": "2021-01-01", "gross_purchase_amount": "15000", "total_number_of_depreciations": 5,
                                    "start_convention": "Full First Period"}),
        );
        for (k, x) in extra.as_object().unwrap() {
            v[k] = x.clone();
        }
        v
    };
    let own = t.insert("Asset", syd(json!({"depreciation_method": "Sum of Years Digits"}))).await;
    assert_eq!(amounts(&own, None), [n("5000"), n("4000"), n("3000"), n("2000"), n("1000")]);
    let beside = t.insert("Asset", syd(json!({"finance_books": [{"finance_book": s.tax.to_string(), "depreciation_method": "Sum of Years Digits"}]}))).await;
    assert_eq!(amounts(&beside, None), [n("3000"); 5], "straight line in the common books");
    assert_eq!(amounts(&beside, Some(s.tax)), [n("5000"), n("4000"), n("3000"), n("2000"), n("1000")], "sum of years in the tax book");
    let odd =
        t.k.insert(
            &t.admin,
            "Asset",
            obj(syd(json!({"depreciation_method": "Sum of Years Digits", "total_number_of_depreciations": 30, "frequency_of_depreciation": 1}))),
        )
        .await;
    assert!(matches!(odd, Err(ref e) if validation(e, "whole years")), "{odd:?}");
}

/// A truck of 50,000 with a salvage value of 5,000, expected to run 100,000 km.
async fn usage_becomes_depreciation(t: &T, s: &Setup) {
    let truck = t
        .insert(
            "Asset",
            asset(
                s,
                json!({"asset_name": "Truck", "purchase_date": "2025-01-01", "gross_purchase_amount": "50000", "salvage_value": "5000",
                            "depreciation_method": "Units of Production", "total_number_of_depreciations": 60, "frequency_of_depreciation": 1,
                            "total_estimated_units": "100000", "usage_unit": "km"}),
            ),
        )
        .await;
    assert!(plan(&truck, None).is_empty(), "nothing is planned ahead");
    let truck = uid(&truck);
    t.submit("Asset", truck).await;
    let a = &t.admin;
    let first = t.usage(a, truck, "2025-01-31", "2000").await.expect("usage");
    assert_eq!((dec(&first["depreciation_amount"]), first["units_left"].as_str()), (n("900"), Some("98000")));
    t.usage(a, truck, "2025-01-31", "2000").await.expect("the same again");
    assert_eq!(plan(&t.get("Asset", truck).await, None), [("2025-01-31".to_string(), n("900"), false)], "one row for the period");
    t.usage(a, truck, "2025-01-31", "3000").await.expect("corrected");
    let x = t.get("Asset", truck).await;
    assert_eq!(plan(&x, None), [("2025-01-31".to_string(), n("1350"), false)]);
    assert_eq!(dec(&rows(&x, "schedule")[0]["units"]), n("3000"));
    t.upkeep().await;
    assert_eq!(t.entries(truck).await, 1, "booked by exactly one entry");
    let booked_period = t.usage(a, truck, "2025-01-31", "100").await;
    assert!(matches!(booked_period, Err(ref e) if validation(e, "booked up to 2025-01-31")), "{booked_period:?}");
    t.usage(a, truck, "2025-02-28", "500").await.expect("usage");
    t.usage(a, truck, "2025-02-28", "0").await.expect("taken back");
    assert_eq!(plan(&t.get("Asset", truck).await, None).len(), 1, "0 units removes the unbooked row");
    let last = t.usage(a, truck, "2025-03-31", "500000").await.expect("beyond the estimate");
    assert_eq!(dec(&last["depreciation_amount"]), n("43650"), "the rest, to salvage exactly");
    t.upkeep().await;
    let x = t.get("Asset", truck).await;
    assert_eq!((x["status"].clone(), dec(&x["value_after_depreciation"])), (json!("Fully Depreciated"), n("5000")));
    t.posted_once(truck).await;
}

/// A forklift of 10,000 expected to run 1,000 hours, its usage recorded through the gate.
async fn usage_through_the_gate_repeats_safely(t: &T, s: &Setup) -> Uuid {
    let forklift = t
        .insert(
            "Asset",
            asset(
                s,
                json!({"asset_name": "Forklift", "purchase_date": "2025-01-01", "gross_purchase_amount": "10000", "depreciation_method": "Units of Production",
                            "total_number_of_depreciations": 60, "frequency_of_depreciation": 1, "total_estimated_units": "1000", "usage_unit": "hours"}),
            ),
        )
        .await;
    let forklift = uid(&forklift);
    t.submit("Asset", forklift).await;
    let call = |units: &str| {
        Invocation::new("assets.asset.record_usage", json!({"id": forklift.to_string(), "params": {"period_end": "2025-01-31", "units": units}})).key("u1")
    };
    let once = t.k.invoke(&t.admin, call("100")).await.expect("usage");
    assert!(!once.repeated);
    assert_eq!(dec(&once.result["depreciation_amount"]), n("1000"));
    let again = t.k.invoke(&t.admin, call("100")).await.expect("repeat");
    assert!(again.repeated, "the second answer is the first's");
    assert_eq!(plan(&t.get("Asset", forklift).await, None), [("2025-01-31".to_string(), n("1000"), false)]);
    let changed = t.k.invoke(&t.admin, call("150")).await;
    assert!(matches!(changed, Err(Error::Refused { code: "input_changed", .. })), "{changed:?}");
    forklift
}

async fn who_may_record_usage(t: &T, forklift: Uuid, straight_line: Uuid) {
    let user = t.user("user@acme.test", "Asset User").await;
    let refused = t.usage(&user, forklift, "2025-01-31", "100").await;
    assert!(matches!(refused, Err(Error::Forbidden(_))), "an Asset User only reads assets: {refused:?}");
    let future = (chrono::Utc::now().date_naive() + chrono::Duration::days(40)).to_string();
    let later = t.usage(&t.admin, forklift, &future, "100").await;
    assert!(matches!(later, Err(ref e) if validation(e, "today or before")), "{later:?}");
    let not_offered = t.usage(&t.admin, straight_line, "2025-01-31", "100").await;
    assert!(matches!(not_offered, Err(ref e) if validation(e, "not available")), "{not_offered:?}");
}

/// The forklift's value is halved between two usages: the planned row halves and keeps its units.
async fn a_revaluation_between_usages_is_carried(t: &T, s: &Setup, forklift: Uuid) {
    t.upkeep().await;
    t.usage(&t.admin, forklift, "2025-03-31", "200").await.expect("usage");
    let x = t.get("Asset", forklift).await;
    assert_eq!(plan(&x, None).last().map(|r| (r.1, r.2)), Some((n("2000"), false)), "9,000 left over 900 hours");
    let expenses = t.find_one("Account", json!({"account_name": "Administrative Expenses", "company": s.company.to_string()})).await;
    let adjust = t
        .insert(
            "AssetValueAdjustment",
            json!({"asset": forklift.to_string(), "adjustment_date": "2025-02-28", "new_asset_value": "4500", "difference_account": expenses["id"]}),
        )
        .await;
    t.submit("AssetValueAdjustment", uid(&adjust)).await;
    let x = t.get("Asset", forklift).await;
    let row = rows(&x, "schedule").into_iter().last().unwrap();
    assert_eq!((dec(&row["depreciation_amount"]), dec(&row["units"]), row["booked"].clone()), (n("1000"), n("200"), json!(false)));
    t.usage(&t.admin, forklift, "2025-04-30", "10000").await.expect("the rest");
    let x = t.get("Asset", forklift).await;
    assert_eq!(unbooked(&x, None), dec(&x["value_after_depreciation"]), "the plan still ends at salvage");
    t.upkeep().await;
    let x = t.get("Asset", forklift).await;
    assert_eq!((x["status"].clone(), dec(&x["value_after_depreciation"])), (json!("Fully Depreciated"), n("0")));
    t.posted_once(forklift).await;
}

fn years(table: &Doc) -> Vec<(i64, Decimal)> {
    let mut v: Vec<(i64, Decimal)> = rows(table, "rows").iter().map(|r| (r["year"].as_i64().unwrap(), dec(&r["percent"]))).collect();
    v.sort_by_key(|r| r.0);
    v
}

async fn the_seeded_tables_total_100(t: &T) {
    let tables = t.list("DepreciationTable", &json!({})).await;
    assert_eq!(tables.len(), 6, "{tables:?}");
    for table in &tables {
        let full = t.get("DepreciationTable", uid(table)).await;
        assert_eq!(dec(&full["total_percent"]), n("100"), "{}", full["table_name"]);
        let y = years(&full);
        assert!(y.iter().enumerate().all(|(i, r)| r.0 == i as i64 + 1), "{}: {y:?}", full["table_name"]);
    }
    let five = t.find_one("DepreciationTable", json!({"table_name": "US GDS 5-year, half-year"})).await;
    let five = t.get("DepreciationTable", uid(&five)).await;
    assert_eq!(years(&five).len(), 6, "a five-year life in six rows: the half year is in the table");
}

async fn table_id(t: &T, name: &str) -> String {
    t.find_one("DepreciationTable", json!({"table_name": name})).await["id"].as_str().unwrap().to_string()
}

/// A lathe of 10,000: straight line over five years in the common books, the five-year table in the tax book.
async fn a_tax_book_depreciates_by_a_table(t: &T, s: &Setup) {
    let five = table_id(t, "US GDS 5-year, half-year").await;
    let lathe = t
        .insert(
            "Asset",
            asset(
                s,
                json!({"asset_name": "Lathe", "purchase_date": "2019-06-01", "gross_purchase_amount": "10000", "total_number_of_depreciations": 5,
                            "start_convention": "Full First Period",
                            "finance_books": [{"finance_book": s.tax.to_string(), "depreciation_method": "Table", "depreciation_table": five,
                                               "depreciation_start_date": "2019-12-31"}]}),
            ),
        )
        .await;
    assert_eq!(amounts(&lathe, None), [n("2000"); 5]);
    assert_eq!(amounts(&lathe, Some(s.tax)), [n("2000"), n("3200"), n("1920"), n("1152"), n("1152"), n("576")]);
    assert_eq!(rows(&lathe, "finance_books")[0]["total_number_of_depreciations"], json!(6), "the life is the table's");
    let lathe = uid(&lathe);
    t.submit("Asset", lathe).await;
    t.upkeep().await;
    t.upkeep().await;
    let x = t.get("Asset", lathe).await;
    assert_eq!(booked(&x, Some(s.tax)).len(), 6, "every year of the table booked");
    assert_eq!(dec(&rows(&x, "finance_books")[0]["value_after_depreciation"]), n("0"));
    t.posted_once(lathe).await;
}

async fn a_table_changed_later_leaves_a_submitted_asset_alone(t: &T, s: &Setup) {
    let made = t.insert("DepreciationTable", json!({"table_name": "Two years", "rows": [{"year": 1, "percent": "60"}, {"year": 2, "percent": "40"}]})).await;
    let table = uid(&made);
    let by_table = |name: &str| {
        asset(
            s,
            json!({"asset_name": name, "purchase_date": "2024-01-01", "gross_purchase_amount": "1000", "depreciation_method": "Table",
                        "depreciation_table": table.to_string(), "start_convention": "Full First Period"}),
        )
    };
    let kept = t.insert("Asset", by_table("Kept")).await;
    assert_eq!(amounts(&kept, None), [n("600"), n("400")]);
    let kept = uid(&kept);
    t.submit("Asset", kept).await;
    let draft = uid(&t.insert("Asset", by_table("Draft")).await);
    t.k.update(&t.admin, "DepreciationTable", table, obj(json!({"rows": [{"year": 1, "percent": "50"}, {"year": 2, "percent": "50"}]})), None)
        .await
        .expect("the table changes");
    assert_eq!(amounts(&t.get("Asset", kept).await, None), [n("600"), n("400")], "the submitted plan stays");
    let again = t.k.update(&t.admin, "Asset", draft, obj(json!({"asset_name": "Draft again"})), None).await.expect("save the draft");
    assert_eq!(amounts(&again, None), [n("500"), n("500")], "a draft takes the table as it is now");
}

async fn a_table_must_total_100_and_run_without_gaps(t: &T) {
    let short =
        t.k.insert(&t.admin, "DepreciationTable", obj(json!({"table_name": "Short", "rows": [{"year": 1, "percent": "50"}, {"year": 2, "percent": "40"}]})))
            .await;
    assert!(matches!(short, Err(ref e) if validation(e, "total 100")), "{short:?}");
    let gap =
        t.k.insert(&t.admin, "DepreciationTable", obj(json!({"table_name": "Gap", "rows": [{"year": 1, "percent": "50"}, {"year": 3, "percent": "50"}]})))
            .await;
    assert!(matches!(gap, Err(ref e) if validation(e, "without a gap")), "{gap:?}");
}

async fn an_asset_user_cannot_make_a_table(t: &T) {
    let user = t.user("tables@acme.test", "Asset User").await;
    let made = t.k.insert(&user, "DepreciationTable", obj(json!({"table_name": "Mine", "rows": [{"year": 1, "percent": "100"}]}))).await;
    assert!(matches!(made, Err(Error::Forbidden(_))), "{made:?}");
}

async fn a_table_needs_yearly_periods(t: &T, s: &Setup) {
    let five = table_id(t, "US GDS 5-year, half-year").await;
    let monthly =
        t.k.insert(
            &t.admin,
            "Asset",
            obj(asset(
                s,
                json!({"asset_name": "Monthly", "purchase_date": "2024-01-01", "gross_purchase_amount": "1000", "depreciation_method": "Table",
                                "depreciation_table": five, "frequency_of_depreciation": 1}),
            )),
        )
        .await;
    assert!(matches!(monthly, Err(ref e) if validation(e, "frequency_of_depreciation") && validation(e, "yearly periods")), "{monthly:?}");
}

/// Whether `first`'s transaction holds `other` up before `other` is done (without a lock it is just
/// done): one or the other comes, however loaded the machine.
async fn holds_up<R>(k: &Kernel, first: &mut ferrum_kernel::Tx, other: &tokio::task::JoinHandle<R>) -> bool {
    let pid: i32 = sqlx::query_scalar("select pg_backend_pid()").fetch_one(&mut **first).await.unwrap();
    for _ in 0..2400 {
        let waits: bool = sqlx::query_scalar("select exists (select 1 from pg_stat_activity where $1 = any(pg_blocking_pids(pid)))")
            .bind(pid)
            .fetch_one(&k.db.pool)
            .await
            .unwrap();
        if waits || other.is_finished() {
            return waits;
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    false
}

fn linked(doc: &Doc, k: &str) -> Uuid {
    doc[k].as_str().unwrap_or_else(|| panic!("{k} is empty")).parse().unwrap()
}

/// Ten chairs of 10,000 (salvage 500, straight over five years; a tax book over four), then a
/// capitalized repair of 1,000 (after the first year's 1,900 and the tax book's 2,375), an
/// impairment of 500 in every book and a revaluation of 300 in the tax book alone, then 3 split
/// off. The part carries 3/10 of the common 500 (150.00) and of the tax book's 300 (90.00).
async fn a_split_after_a_repair_and_a_revaluation_adds_up(t: &T, s: &Setup) -> (Uuid, Uuid, Vec<(&'static str, Uuid)>) {
    let expenses = t.account(s.company, "Administrative Expenses").await;
    let chairs = t
        .insert(
            "Asset",
            asset(
                s,
                json!({"asset_name": "Chairs", "asset_quantity": 10, "purchase_date": "2024-04-01", "gross_purchase_amount": "10000", "salvage_value": "500",
                       "total_number_of_depreciations": 5, "start_convention": "Full First Period", "depreciation_start_date": "2025-03-31",
                       "finance_books": [{"finance_book": s.tax.to_string(), "total_number_of_depreciations": 4, "depreciation_start_date": "2025-03-31"}]}),
            ),
        )
        .await;
    let chairs = uid(&chairs);
    t.submit("Asset", chairs).await;
    let repair = t
        .insert(
            "AssetRepair",
            json!({"asset": chairs.to_string(), "failure_date": "2025-04-10", "description": "Frames rewelded", "repair_cost": "1000", "capitalize_repair_cost": true,
                   "expense_account": expenses.to_string(), "repair_status": "Completed", "completion_date": "2025-04-15"}),
        )
        .await;
    let repair = uid(&repair);
    t.submit("AssetRepair", repair).await;
    // 10,000 + 1,000 - 1,900 booked = 9,100; written down by 500 to 8,600 in every book.
    let impairment = t
        .insert(
            "AssetValueAdjustment",
            json!({"asset": chairs.to_string(), "adjustment_date": "2025-06-30", "new_asset_value": "8600", "difference_account": expenses.to_string()}),
        )
        .await;
    let impairment = uid(&impairment);
    t.submit("AssetValueAdjustment", impairment).await;
    // In the tax book 10,500 - 2,375 = 8,125, revalued up by 300.
    let revaluation = t
        .insert(
            "AssetValueAdjustment",
            json!({"asset": chairs.to_string(), "finance_book": s.tax.to_string(), "adjustment_date": "2025-07-31", "new_asset_value": "8425",
                   "difference_account": expenses.to_string()}),
        )
        .await;
    let revaluation = uid(&revaluation);
    t.submit("AssetValueAdjustment", revaluation).await;
    let whole = t.get("Asset", chairs).await;
    let before = [figures(&whole, None), figures(&whole, Some(s.tax))];
    assert_eq!(
        before,
        [[n("10500"), n("1900"), n("8600"), n("500")], [n("10800"), n("2375"), n("8425"), n("500")]],
        "cost, depreciated, net book value, salvage"
    );

    let done = t.k.run_action(&t.admin, "Asset", chairs, "split_asset", json!({"split_qty": 3})).await.expect("a split after value changes");
    let part = linked(done.as_object().unwrap(), "asset");
    let (kept, three) = (t.get("Asset", chairs).await, t.get("Asset", part).await);
    let tax_row = |x: &Doc| rows(x, "finance_books").into_iter().find(|r| r["finance_book"] == json!(s.tax.to_string())).unwrap();
    assert_eq!((dec(&three["carried_cost"]), dec(&tax_row(&three)["carried_cost"])), (n("150"), n("90")), "3/10 of 500 and of 300");
    assert_eq!((dec(&kept["carried_cost"]), dec(&tax_row(&kept)["carried_cost"])), (n("-150"), n("-90")));
    assert_eq!(
        [figures(&three, None), figures(&three, Some(s.tax))],
        [[n("3150"), n("570"), n("2580"), n("150")], [n("3240"), n("712.5"), n("2527.5"), n("150")]],
        "the part's share in each book"
    );
    for (i, bk) in [None, Some(s.tax)].into_iter().enumerate() {
        let (a, b) = (figures(&kept, bk), figures(&three, bk));
        for f in 0..4 {
            assert_eq!(a[f] + b[f], before[i][f], "book {bk:?}, figure {f}: nothing made or lost");
        }
    }
    // Each plan still ends at its salvage, now and after the upkeep books 2026.
    for round in 0..2 {
        for x in [chairs, part] {
            let x = t.get("Asset", x).await;
            for bk in [None, Some(s.tax)] {
                let f = figures(&x, bk);
                assert_eq!(unbooked(&x, bk), f[2] - f[3], "round {round}, {} units, book {bk:?}", x["asset_quantity"]);
            }
        }
        t.upkeep().await;
    }
    t.posted_once_together(&[chairs, part]).await;
    (chairs, part, vec![("AssetRepair", repair), ("AssetValueAdjustment", impairment), ("AssetValueAdjustment", revaluation)])
}

/// What the part carries cannot be taken back from under it; a repair made after the split can.
async fn a_shared_repair_cannot_be_cancelled(t: &T, s: &Setup, chairs: Uuid, part: Uuid, shared: &[(&'static str, Uuid)]) {
    let number = t.get("Asset", part).await["number"].as_str().unwrap().to_string();
    for (entity, d) in shared {
        let undone = t.k.cancel(&t.admin, entity, *d, None).await;
        assert!(matches!(undone, Err(Error::Invalid(ref m)) if m.contains(&number) && m.contains("split off")), "{entity}: {undone:?}");
    }
    let cost = dec(&t.get("Asset", chairs).await["total_asset_cost"]);
    let expenses = t.account(s.company, "Administrative Expenses").await;
    let later = t
        .insert(
            "AssetRepair",
            json!({"asset": chairs.to_string(), "failure_date": "2026-03-20", "description": "Castors", "repair_cost": "200", "capitalize_repair_cost": true,
                   "expense_account": expenses.to_string(), "repair_status": "Completed", "completion_date": "2026-03-31"}),
        )
        .await;
    let later = uid(&later);
    t.submit("AssetRepair", later).await;
    assert_eq!(dec(&t.get("Asset", chairs).await["total_asset_cost"]), cost + n("200"));
    t.cancel("AssetRepair", later).await;
    assert_eq!(dec(&t.get("Asset", chairs).await["total_asset_cost"]), cost, "made after the split, it cancels as before");
}

/// Ten stools of 5,000 (1,000 a year from 31 Mar 2025); 3 scrapped on 31 Mar 2026 in one document:
/// they leave with 1,500 of cost and 600 of depreciation, a loss of 900.
async fn three_of_ten_are_scrapped_in_one_step(t: &T, s: &Setup) -> Uuid {
    let stools = t
        .insert(
            "Asset",
            asset(
                s,
                json!({"asset_name": "Stools", "asset_quantity": 10, "purchase_date": "2024-04-01", "gross_purchase_amount": "5000",
                       "total_number_of_depreciations": 5, "start_convention": "Full First Period", "depreciation_start_date": "2025-03-31"}),
            ),
        )
        .await;
    let stools = uid(&stools);
    t.submit("Asset", stools).await;
    let draft = t.insert("AssetDisposal", json!({"asset": stools.to_string(), "disposal_type": "Scrap", "disposal_date": "2026-03-31", "units": 3})).await;
    assert_eq!((dec(&draft["gross_amount"]), dec(&draft["net_book_value"])), (n("1500"), n("1500")), "the draft previews three tenths");
    let scrap = uid(&draft);
    t.submit("AssetDisposal", scrap).await;
    let done = t.get("AssetDisposal", scrap).await;
    let part = linked(&done, "asset");
    assert_ne!(part, stools, "the disposal now names the part");
    let p = t.get("Asset", part).await;
    assert_eq!((p["asset_quantity"].clone(), p["status"].clone(), p["split_from"].clone()), (json!(3), json!("Scrapped"), json!(stools.to_string())));
    let g = t.get("Asset", stools).await;
    assert_eq!((g["asset_quantity"].clone(), g["status"].clone(), dec(&g["total_asset_cost"])), (json!(7), json!("Submitted"), n("3500")));
    assert_eq!(
        (dec(&done["gross_amount"]), dec(&done["accumulated_depreciation"]), dec(&done["net_book_value"]), dec(&done["gain_or_loss"])),
        (n("1500"), n("600"), n("900"), n("-900"))
    );
    let furniture = t.account(s.company, "Furniture and Fixtures").await;
    assert_eq!(t.gl_for(furniture, &[scrap]).await, n("-1500"), "the fixed asset account gives up the part's cost");
    assert_eq!(t.gl_for(linked(&done, "disposal_account"), &[scrap]).await, n("900"), "the loss is the part's net book value");
    assert_eq!(t.postings(scrap).await, 1);
    t.balanced(s.company, None).await;
    t.posted_once_together(&[stools, part]).await;
    t.cancel("AssetDisposal", scrap).await;
    let p = t.get("Asset", part).await;
    assert_eq!((p["asset_quantity"].clone(), p["disposal"].clone(), p["status"].clone()), (json!(3), Value::Null, json!("Partially Depreciated")));
    assert_eq!(dec(&p["value_after_depreciation"]), n("900"), "back in service as an asset of its own");
    assert_eq!(t.gl_for(furniture, &[scrap]).await, Decimal::ZERO, "reversed");
    assert_eq!(t.get("Asset", stools).await["asset_quantity"], json!(7), "nothing merges back");
    stools
}

async fn units_are_bounded_and_guarded(t: &T, stools: Uuid) {
    for bad in [0, 8] {
        let made = t
            .k
            .insert(&t.admin, "AssetDisposal", obj(json!({"asset": stools.to_string(), "disposal_type": "Scrap", "disposal_date": "2026-03-31", "units": bad})))
            .await;
        assert!(matches!(made, Err(ref e) if validation(e, "units")), "{bad} of 7: {made:?}");
    }
    let user = t.user("disposals@acme.test", "Asset User").await;
    let split = t.k.run_action(&user, "Asset", stools, "split_asset", json!({"split_qty": 1})).await;
    assert!(matches!(split, Err(Error::Forbidden(_))), "{split:?}");
    let draft =
        uid(&t.insert("AssetDisposal", json!({"asset": stools.to_string(), "disposal_type": "Scrap", "disposal_date": "2026-03-31", "units": 1})).await);
    let submitted = t.k.submit(&user, "AssetDisposal", draft, None).await;
    assert!(matches!(submitted, Err(Error::Forbidden(_) | Error::NotFound(_))), "{submitted:?}");
    t.k.delete(&t.admin, "AssetDisposal", draft, None).await.expect("drop the draft");
    assert_eq!(t.get("Asset", stools).await["asset_quantity"], json!(7));
}

/// 2 of the 7 sold for 500: 1,000 of cost less 400 depreciated, a loss of 100 on the part alone.
async fn two_of_seven_are_sold_through_one_invoice(t: &T, s: &Setup, stools: Uuid) {
    let buyer = uid(&t.insert("Customer", json!({"customer_name": "Second-hand Seats"})).await);
    let sale = t
        .insert(
            "AssetDisposal",
            json!({"asset": stools.to_string(), "disposal_type": "Sell", "disposal_date": "2026-03-31", "customer": buyer.to_string(), "sale_amount": "500", "units": 2}),
        )
        .await;
    let sale = uid(&sale);
    let made = t.k.run_action(&t.admin, "AssetDisposal", sale, "make_sales_invoice", json!({})).await.expect("invoice");
    let si = linked(made.as_object().unwrap(), "id");
    t.submit("SalesInvoice", si).await;
    let done = t.get("AssetDisposal", sale).await;
    assert_eq!(done["docstatus"], json!(1), "the invoice submitted the disposal");
    let part = linked(&done, "asset");
    assert_ne!(part, stools);
    assert_eq!(t.get("Asset", part).await["status"], json!("Sold"));
    assert_eq!(t.get("Asset", stools).await["asset_quantity"], json!(5));
    assert_eq!(
        (dec(&done["gross_amount"]), dec(&done["accumulated_depreciation"]), dec(&done["net_book_value"]), dec(&done["proceeds"]), dec(&done["gain_or_loss"])),
        (n("1000"), n("400"), n("600"), n("500"), n("-100"))
    );
    assert_eq!(t.postings(sale).await, 1, "one disposal entry");
    let furniture = t.account(s.company, "Furniture and Fixtures").await;
    assert_eq!(t.gl_for(furniture, &[si, sale]).await, n("-1000"), "the invoice and the disposal take out the part's cost");
    t.balanced(s.company, None).await;
}

async fn a_split_through_the_gate_repeats_safely(t: &T, stools: Uuid) {
    let call = || Invocation::new("assets.asset.split_asset", json!({"id": stools.to_string(), "params": {"split_qty": 1}})).key("split-1");
    let once = t.k.invoke(&t.admin, call()).await.expect("split");
    assert!(!once.repeated);
    let again = t.k.invoke(&t.admin, call()).await.expect("repeat");
    assert!(again.repeated, "the second answer is the first's");
    assert_eq!(again.result["asset"], once.result["asset"]);
    assert_eq!(t.get("Asset", stools).await["asset_quantity"], json!(4));
    assert_eq!(t.list("Asset", &json!({"split_from": stools.to_string()})).await.len(), 3, "the scrap's, the sale's and this one");
}

/// Two partial disposals of the 4 stools left, drafted together: 1, then 4. The second waits for the
/// first, then finds 3 and is refused; neither posts twice.
async fn a_partial_disposal_submitted_twice_posts_once(t: &T, s: &Setup, stools: Uuid) {
    let draft = |units: i64| json!({"asset": stools.to_string(), "disposal_type": "Scrap", "disposal_date": "2026-03-31", "units": units});
    let one = uid(&t.insert("AssetDisposal", draft(1)).await);
    let four = uid(&t.insert("AssetDisposal", draft(4)).await);
    let mut first = t.k.db.tenant_tx(t.tenant).await.unwrap();
    t.k.submit_tx(&t.admin, &mut first, "AssetDisposal", one, None).await.expect("the first");
    let (k, admin) = (t.k.clone(), t.admin.clone());
    let other = tokio::spawn(async move { k.submit(&admin, "AssetDisposal", four, None).await });
    assert!(holds_up(&t.k, &mut first, &other).await, "the second waits for the first");
    first.commit().await.unwrap();
    let late = other.await.unwrap();
    assert!(matches!(late, Err(ref e) if validation(e, "units")), "3 are left, not 4: {late:?}");
    let again = t.k.submit(&t.admin, "AssetDisposal", one, None).await;
    assert!(again.is_err(), "a disposal is submitted once: {again:?}");
    assert_eq!((t.postings(one).await, t.postings(four).await), (1, 0));
    assert_eq!(t.get("Asset", stools).await["asset_quantity"], json!(3));
    assert_eq!(t.list("Asset", &json!({"split_from": stools.to_string()})).await.len(), 4);
    t.balanced(s.company, None).await;
}

/// A second company of the same currency (its chart, years and a machinery category with accounts in
/// both), a third in another currency, and the accounts a transfer carries what is owed on.
struct Trade {
    b: Uuid,
    c: Uuid,
    machinery: Uuid,
    tools: Uuid,
    owed: Uuid,
    owes: Uuid,
}

async fn trade(t: &T, s: &Setup) -> Trade {
    let inr = t.find_one("Currency", json!({"code": "INR"})).await;
    let usd = t.find_one("Currency", json!({"code": "USD"})).await;
    let b = uid(&t.insert("Company", json!({"company_name": "Acme Trading", "abbr": "AT", "default_currency": inr["id"]})).await);
    let c = uid(&t.insert("Company", json!({"company_name": "Acme Inc", "abbr": "AINC", "default_currency": usd["id"]})).await);
    for y in 2019..=2026 {
        if t.list("FiscalYear", &json!({"company": b.to_string(), "start_date": format!("{y}-04-01")})).await.is_empty() {
            t.insert("FiscalYear", json!({"year_name": format!("AT {y}-{:02}", (y + 1) % 100), "company": b.to_string(), "start_date": format!("{y}-04-01"), "end_date": format!("{}-03-31", y + 1)}))
                .await;
        }
    }
    let plant = |co: Uuid| async move { t.account(co, "Plant and Machinery").await };
    let (pa, pb) = (plant(s.company).await, plant(b).await);
    let machinery = uid(&t
        .insert(
            "AssetCategory",
            json!({"category_name": "Machinery", "total_number_of_depreciations": 4,
                   "accounts": [{"company": s.company.to_string(), "fixed_asset_account": pa.to_string()}, {"company": b.to_string(), "fixed_asset_account": pb.to_string()}]}),
        )
        .await);
    let tools = uid(&t
        .insert("AssetCategory", json!({"category_name": "Tools", "total_number_of_depreciations": 4, "accounts": [{"company": s.company.to_string(), "fixed_asset_account": pa.to_string()}]}))
        .await);
    Trade { b, c, machinery, tools, owed: t.account(s.company, "Accrued Income").await, owes: t.account(b, "Accrued Expenses").await }
}

/// A machine of 12,000 in the first company, straight over four years from 2023 (31 Dec each).
async fn machine(t: &T, s: &Setup, tr: &Trade, name: &str, extra: Value) -> Uuid {
    let mut v = asset(
        s,
        json!({"asset_name": name, "asset_category": tr.machinery.to_string(), "purchase_date": "2023-01-01", "gross_purchase_amount": "12000",
               "total_number_of_depreciations": 4, "start_convention": "Full First Period", "depreciation_start_date": "2023-12-31"}),
    );
    for (k, x) in extra.as_object().unwrap() {
        v[k] = x.clone();
    }
    let m = uid(&t.insert("Asset", v).await);
    t.submit("Asset", m).await;
    m
}

fn transfer(s: &Setup, tr: &Trade, asset: Uuid, on: &str) -> Value {
    json!({"asset": asset.to_string(), "disposal_type": "Transfer", "disposal_date": on, "to_company": tr.b.to_string(), "to_location": s.location.to_string(),
           "transfer_account": tr.owed.to_string(), "to_transfer_account": tr.owes.to_string()})
}

/// Out on 30 Jun 2025: 2023 and 2024 (3,000 each) and 181 of 2025's 365 days (1,487.67) booked;
/// 4,512.33 crosses, and the second company spreads it over 2025 and 2026.
async fn an_asset_moves_between_companies_at_book_value(t: &T, s: &Setup, tr: &Trade) -> Uuid {
    let m = machine(t, s, tr, "Lathe", json!({})).await;
    let d = uid(&t.insert("AssetDisposal", transfer(s, tr, m, "2025-06-30")).await);
    t.submit("AssetDisposal", d).await;
    let done = t.get("AssetDisposal", d).await;
    assert_eq!(
        (dec(&done["gross_amount"]), dec(&done["accumulated_depreciation"]), dec(&done["net_book_value"]), dec(&done["proceeds"]), dec(&done["gain_or_loss"])),
        (n("12000"), n("7487.67"), n("4512.33"), n("4512.33"), Decimal::ZERO)
    );
    assert!(done["disposal_account"].is_null(), "no gain or loss account");
    let a = t.get("Asset", m).await;
    assert_eq!(a["status"], json!("Transferred"));
    let b = t.get("Asset", linked(&done, "new_asset")).await;
    assert_eq!(
        (b["company"].clone(), b["transferred_from"].clone(), b["docstatus"].clone(), b["status"].clone()),
        (json!(tr.b.to_string()), json!(m.to_string()), json!(1), json!("Partially Depreciated"))
    );
    assert_eq!(
        (dec(&b["gross_purchase_amount"]), dec(&b["opening_accumulated_depreciation"]), dec(&b["value_after_depreciation"])),
        (n("12000"), n("7487.67"), n("4512.33"))
    );
    assert_eq!(plan(&b, None), [("2025-12-31".to_string(), n("2256.17"), false), ("2026-12-31".to_string(), n("2256.16"), false)], "ends at salvage");
    assert_eq!(t.postings(d).await, 2, "one document, an entry in each company");
    let (pa, pb) = (t.account(s.company, "Plant and Machinery").await, t.account(tr.b, "Plant and Machinery").await);
    assert_eq!((t.gl_for(pa, &[d]).await, t.gl_for(pb, &[d]).await), (n("-12000"), n("12000")), "the cost leaves one and enters the other");
    let acc = |co: Uuid| async move { t.account(co, "Accumulated Depreciation").await };
    let (acc_a, acc_b) = (acc(s.company).await, acc(tr.b).await);
    assert_eq!((t.gl_for(acc_a, &[d]).await, t.gl_for(acc_b, &[d]).await), (n("7487.67"), n("-7487.67")));
    assert_eq!((t.gl_for(tr.owed, &[d]).await, t.gl_for(tr.owes, &[d]).await), (n("4512.33"), n("-4512.33")), "owed at the net book value");
    t.balanced(s.company, None).await;
    t.balanced(tr.b, None).await;
    d
}

/// A tax book over three years: 4,000 a year, 9,983.56 by 30 Jun 2025; the second company's tax row
/// opens at that and carries the 2,016.44 left; the book's own entries mirror 2,495.89.
async fn a_finance_book_crosses_with_its_own_value(t: &T, s: &Setup, tr: &Trade) {
    let m = machine(
        t,
        s,
        tr,
        "Press",
        json!({"finance_books": [{"finance_book": s.tax.to_string(), "total_number_of_depreciations": 3, "depreciation_start_date": "2023-12-31"}]}),
    )
    .await;
    let d = uid(&t.insert("AssetDisposal", transfer(s, tr, m, "2025-06-30")).await);
    t.submit("AssetDisposal", d).await;
    let done = t.get("AssetDisposal", d).await;
    let in_book = &done["book_values"][0];
    assert_eq!((dec(&in_book["net_book_value"]), dec(&in_book["gain_or_loss"])), (n("2016.44"), Decimal::ZERO));
    let b = t.get("Asset", linked(&done, "new_asset")).await;
    let row = rows(&b, "finance_books").into_iter().find(|r| r["finance_book"] == json!(s.tax.to_string())).expect("the tax book crosses");
    assert_eq!((dec(&row["opening_accumulated_depreciation"]), dec(&row["value_after_depreciation"])), (n("9983.56"), n("2016.44")));
    assert_eq!(unbooked(&b, Some(s.tax)), n("2016.44"), "its plan ends at salvage");
    assert_eq!(t.postings(d).await, 4, "the common entry and the book's own, in each company");
    // Summed over every entry, as the tax book sees them.
    assert_eq!((t.gl_for(tr.owed, &[d]).await, t.gl_for(tr.owes, &[d]).await), (n("2016.44"), n("-2016.44")));
    for co in [s.company, tr.b] {
        t.balanced(co, None).await;
        t.balanced(co, Some(s.tax)).await;
    }
}

/// Cancelling takes the second company's asset back with its entries; once it booked a period that
/// goes too; once it was scrapped there, the cancel is refused in its words.
async fn a_transfer_is_undone_whole(t: &T, s: &Setup, tr: &Trade, first: Uuid) {
    let done = t.get("AssetDisposal", first).await;
    let (m, b) = (linked(&done, "asset"), linked(&done, "new_asset"));
    t.cancel("AssetDisposal", first).await;
    assert_eq!(t.get("Asset", b).await["docstatus"], json!(2), "the second company's asset is cancelled");
    let a = t.get("Asset", m).await;
    assert_eq!((a["status"].clone(), a["disposal"].clone()), (json!("Partially Depreciated"), Value::Null));
    assert_eq!(unbooked(&a, None), dec(&a["value_after_depreciation"]), "its plan is back");
    let pb = t.account(tr.b, "Plant and Machinery").await;
    assert_eq!(t.gl_for(pb, &[first]).await, Decimal::ZERO, "both entries reversed");

    let again = uid(&t.insert("AssetDisposal", transfer(s, tr, m, "2025-06-30")).await);
    t.submit("AssetDisposal", again).await;
    let b = linked(&t.get("AssetDisposal", again).await, "new_asset");
    t.upkeep().await;
    assert!(t.entries(b).await >= 1, "the second company booked 2025");
    t.cancel("AssetDisposal", again).await;
    assert_eq!(t.entries(b).await, 0, "and that entry is reversed with it");

    let third = uid(&t.insert("AssetDisposal", transfer(s, tr, m, "2025-06-30")).await);
    t.submit("AssetDisposal", third).await;
    let b = linked(&t.get("AssetDisposal", third).await, "new_asset");
    let scrap = uid(&t.insert("AssetDisposal", json!({"asset": b.to_string(), "disposal_type": "Scrap", "disposal_date": "2025-12-31"})).await);
    t.submit("AssetDisposal", scrap).await;
    let refused = t.k.cancel(&t.admin, "AssetDisposal", third, None).await;
    assert!(matches!(refused, Err(Error::Invalid(ref m)) if m.contains("sold or scrapped")), "{refused:?}");
    assert_eq!(t.get("Asset", m).await["status"], json!("Transferred"), "nothing undone");
}

async fn transfers_that_must_be_refused(t: &T, s: &Setup, tr: &Trade) {
    let m = machine(t, s, tr, "Drill", json!({})).await;
    let try_ = |v: Value| async move { t.k.insert(&t.admin, "AssetDisposal", obj(v)).await };
    let mut v = transfer(s, tr, m, "2025-06-30");
    v["to_company"] = json!(s.company.to_string());
    assert!(matches!(try_(v).await, Err(ref e) if validation(e, "asset movement")), "the same company");
    let mut v = transfer(s, tr, m, "2025-06-30");
    v["to_company"] = json!(tr.c.to_string());
    assert!(matches!(try_(v).await, Err(ref e) if validation(e, "currencies")), "another currency");
    let mut v = transfer(s, tr, m, "2025-06-30");
    v["transfer_account"] = json!(tr.owes.to_string());
    assert!(matches!(try_(v).await, Err(ref e) if validation(e, "transfer_account")), "an account of the other company");
    let tool = machine(t, s, tr, "Saw", json!({"asset_category": tr.tools.to_string()})).await;
    let none = try_(transfer(s, tr, tool, "2025-06-30")).await;
    assert!(matches!(none, Err(ref e) if validation(e, "has no accounts")), "{none:?}");

    let d = uid(&t.insert("AssetDisposal", transfer(s, tr, m, "2025-06-30")).await);
    let id = t.k.create_user(&t.admin, "only-a@acme.test", "only-a@acme.test", Some("Correct-Horse-9"), &["Asset Manager".into()], false).await.expect("user");
    t.k.set_user_scopes(&t.admin, id, "Company", &[s.company], Some(s.company)).await.expect("scopes");
    let only_a = t.k.load_ctx(t.tenant, id, None, "it".into()).await.expect("ctx");
    let scoped = t.k.submit(&only_a, "AssetDisposal", d, None).await;
    assert!(scoped.is_err(), "a person who may not make an asset in the receiving company cannot send one there");
    let user = t.user("transfer-user@acme.test", "Asset User").await;
    let by_user = t.k.submit(&user, "AssetDisposal", d, None).await;
    assert!(matches!(by_user, Err(Error::Forbidden(_) | Error::NotFound(_))), "{by_user:?}");
    assert_eq!(t.get("AssetDisposal", d).await["docstatus"], json!(0));
    assert_eq!(t.get("Asset", m).await["status"], json!("Submitted"), "nothing moved");
    assert!(t.list("Asset", &json!({"transferred_from": m.to_string()})).await.is_empty());
}

async fn submitting_twice_posts_once(t: &T, s: &Setup, tr: &Trade) {
    let m = machine(t, s, tr, "Mill", json!({})).await;
    let d = uid(&t.insert("AssetDisposal", transfer(s, tr, m, "2025-06-30")).await);
    let mut first = t.k.db.tenant_tx(t.tenant).await.unwrap();
    t.k.submit_tx(&t.admin, &mut first, "AssetDisposal", d, None).await.expect("the first");
    let (k, admin) = (t.k.clone(), t.admin.clone());
    let other = tokio::spawn(async move { k.submit(&admin, "AssetDisposal", d, None).await });
    assert!(holds_up(&t.k, &mut first, &other).await, "the second waits for the first");
    first.commit().await.unwrap();
    let late = other.await.unwrap();
    assert!(matches!(late, Err(Error::Invalid(ref m)) if m.contains("only draft")), "{late:?}");
    assert_eq!(t.postings(d).await, 2, "two entries, once");
    assert_eq!(t.list("Asset", &json!({"transferred_from": m.to_string()})).await.len(), 1);
}

async fn three_units_cross_and_seven_stay(t: &T, s: &Setup, tr: &Trade) {
    let group = machine(t, s, tr, "Pumps", json!({"asset_quantity": 10})).await;
    let mut v = transfer(s, tr, group, "2025-06-30");
    v["units"] = json!(3);
    let d = uid(&t.insert("AssetDisposal", v).await);
    t.submit("AssetDisposal", d).await;
    let done = t.get("AssetDisposal", d).await;
    let (part, b) = (t.get("Asset", linked(&done, "asset")).await, t.get("Asset", linked(&done, "new_asset")).await);
    assert_eq!(
        (part["asset_quantity"].clone(), part["status"].clone(), part["split_from"].clone()),
        (json!(3), json!("Transferred"), json!(group.to_string()))
    );
    assert_eq!((b["asset_quantity"].clone(), dec(&b["gross_purchase_amount"]), dec(&b["value_after_depreciation"])), (json!(3), n("3600"), n("1353.70")));
    let g = t.get("Asset", group).await;
    assert_eq!((g["asset_quantity"].clone(), dec(&g["gross_purchase_amount"])), (json!(7), n("8400")));
}

async fn the_register_follows(t: &T, s: &Setup, tr: &Trade, d: Uuid) {
    let done = t.get("AssetDisposal", d).await;
    let (a, b) = (done["asset"].clone(), done["new_asset"].clone());
    let register = |co: Uuid| async move {
        let p: HashMap<String, String> =
            [("company", co.to_string()), ("as_of", "2025-07-01".to_string())].into_iter().map(|(k, v)| (k.to_string(), v)).collect();
        ferrum_domain::reports::run(&t.k, &t.admin, "fixed_asset_register", &p).await.expect("register")
    };
    let ids = |r: &Value| r["rows"].as_array().unwrap().iter().map(|x| x["asset_id"].clone()).collect::<Vec<_>>();
    assert!(!ids(&register(s.company).await).contains(&a), "gone from the first company");
    assert!(ids(&register(tr.b).await).contains(&b), "in the second");
    let p: HashMap<String, String> = [
        ("company", s.company.to_string()),
        ("disposal_type", "Transfer".to_string()),
        ("from_date", "2025-04-01".to_string()),
        ("to_date", "2026-03-31".to_string()),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_string(), v))
    .collect();
    let out = ferrum_domain::reports::run(&t.k, &t.admin, "asset_disposal_gain_loss", &p).await.expect("disposals");
    let row = out["rows"].as_array().unwrap().iter().find(|r| r["disposal_id"] == json!(d.to_string())).cloned().expect("listed");
    assert_eq!(dec(&row["gain_or_loss"]), Decimal::ZERO);
}

/// A supplier, and boilers: a category that books purchases to capital work in progress, yearly.
struct Buying {
    supplier: Uuid,
    boiler: Uuid,
}

async fn buying(t: &T, s: &Setup) -> Buying {
    let plant = t.account(s.company, "Plant and Machinery").await;
    let boilers = uid(&t
        .insert(
            "AssetCategory",
            json!({"category_name": "Boilers", "total_number_of_depreciations": 5, "frequency_of_depreciation": 12, "start_convention": "Full First Period",
                   "enable_cwip_accounting": true, "accounts": [{"company": s.company.to_string(), "fixed_asset_account": plant.to_string()}]}),
        )
        .await);
    let products = t.find_one("ItemGroup", json!({"group_name": "Products"})).await;
    let nos = t.find_one("Uom", json!({"uom_name": "Nos"})).await;
    let boiler = uid(&t
        .insert(
            "Item",
            json!({"item_code": "BOILER", "item_name": "boiler", "item_group": products["id"], "stock_uom": nos["id"], "is_stock_item": false,
                   "fa_is_fixed_asset": true, "fa_asset_category": boilers.to_string()}),
        )
        .await);
    let supplier = uid(&t.insert("Supplier", json!({"supplier_name": "Heat Works"})).await);
    Buying { supplier, boiler }
}

/// One line of `rate` for a boiler; with `add_to`, added to that asset instead of drafting one.
fn invoice(s: &Setup, by: &Buying, bill: &str, on: &str, rate: &str, add_to: Option<Uuid>) -> Value {
    let mut line = json!({"item": by.boiler.to_string(), "qty": "1", "price_list_rate": rate});
    match add_to {
        Some(a) => line["fa_add_to_asset"] = json!(a.to_string()),
        None => line["fa_asset_location"] = json!(s.location.to_string()),
    }
    json!({"company": s.company.to_string(), "supplier": by.supplier.to_string(), "bill_no": bill, "posting_date": on, "items": [line]})
}

async fn bought(t: &T, v: Value) -> Uuid {
    let pi = uid(&t.insert("PurchaseInvoice", v).await);
    t.submit("PurchaseInvoice", pi).await;
    pi
}

/// A boiler of 50,000, its installation (4,000) and its freight (1,000) on three invoices: one draft
/// of 55,000, moved out of capital work in progress in one entry when it is submitted.
async fn a_draft_asset_collects_three_invoices(t: &T, s: &Setup, by: &Buying) -> Uuid {
    let first = bought(t, invoice(s, by, "HW-1", "2025-04-10", "50000", None)).await;
    let boiler = uid(&t.find_one("Asset", json!({"purchase_invoice": first.to_string()})).await);
    let install = bought(t, invoice(s, by, "HW-2", "2025-04-12", "4000", Some(boiler))).await;
    let freight = bought(t, invoice(s, by, "HW-3", "2025-04-12", "1000", Some(boiler))).await;
    let draft = t.get("Asset", boiler).await;
    assert_eq!((dec(&draft["gross_purchase_amount"]), rows(&draft, "additional_purchases").len(), draft["docstatus"].clone()), (n("55000"), 2, json!(0)));
    let cwip = t.account(s.company, "Capital Work in Progress").await;
    let invoices = [first, install, freight];
    assert_eq!(t.gl_for(cwip, &invoices).await, n("55000"), "every line booked to capital work in progress");
    t.submit("Asset", boiler).await;
    assert_eq!(t.postings(boiler).await, 1, "one capitalization entry");
    let mut all = invoices.to_vec();
    all.push(boiler);
    assert_eq!(t.gl_for(cwip, &all).await, Decimal::ZERO, "capital work in progress is back to zero");
    assert_eq!(t.gl_for(t.account(s.company, "Plant and Machinery").await, &[boiler]).await, n("55000"));
    boiler
}

/// 2,400 more on the boiler in service: the invoice books it to the boiler's own account, Assets posts
/// nothing, the rest of the plan carries it.
async fn an_invoice_adds_cost_to_an_asset_in_service(t: &T, s: &Setup, by: &Buying, boiler: Uuid) -> (Uuid, Vec<(String, Decimal, bool)>) {
    t.upkeep().await;
    let before = t.get("Asset", boiler).await;
    let plan_before = plan(&before, None);
    let v = invoice(s, by, "HW-4", "2026-03-31", "2400", Some(boiler));
    let pi = uid(&t.insert("PurchaseInvoice", v).await);
    let plant = t.account(s.company, "Plant and Machinery").await;
    assert_eq!(rows(&t.get("PurchaseInvoice", pi).await, "items")[0]["expense_account"], json!(plant.to_string()), "the boiler's own fixed asset account");
    t.submit("PurchaseInvoice", pi).await;
    assert_eq!(t.postings(boiler).await, 1, "Assets posted nothing of its own");
    let after = t.get("Asset", boiler).await;
    assert_eq!(dec(&after["total_asset_cost"]), dec(&before["total_asset_cost"]) + n("2400"));
    assert_eq!(unbooked(&after, None), unbooked(&before, None) + n("2400"), "the rows left carry it");
    assert_eq!(unbooked(&after, None), dec(&after["value_after_depreciation"]) - dec(&after["salvage_value"]), "and end at salvage");
    let row = rows(&after, "additional_purchases").into_iter().find(|r| r["purchase_invoice"] == json!(pi.to_string())).expect("its row");
    assert_eq!((dec(&row["amount"]), row["in_service"].clone()), (n("2400"), json!(true)));
    let p: HashMap<String, String> =
        [("company", s.company.to_string()), ("as_of", "2026-03-31".to_string())].into_iter().map(|(k, v)| (k.to_string(), v)).collect();
    let register = ferrum_domain::reports::run(&t.k, &t.admin, "fixed_asset_register", &p).await.expect("register");
    let line = register["rows"].as_array().unwrap().iter().find(|r| r["asset_id"] == json!(boiler.to_string())).cloned().expect("listed");
    assert_eq!(dec(&line["cost"]), t.gl_for(plant, &[boiler, pi]).await, "the register ties to the ledger");
    (pi, plan_before)
}

async fn cancelling_the_later_invoice_takes_it_back(t: &T, s: &Setup, boiler: Uuid, pi: Uuid, plan_before: &[(String, Decimal, bool)]) {
    t.cancel("PurchaseInvoice", pi).await;
    let x = t.get("Asset", boiler).await;
    assert_eq!((dec(&x["total_asset_cost"]), rows(&x, "additional_purchases").len()), (n("55000"), 2));
    assert_eq!(plan(&x, None), plan_before, "the plan as it was");
    assert_eq!(t.gl_for(t.account(s.company, "Plant and Machinery").await, &[pi]).await, Decimal::ZERO);
}

async fn what_is_refused_when_adding(t: &T, s: &Setup, tr: &Trade, by: &Buying) {
    let try_ = |v: Value| async move { t.k.insert(&t.admin, "PurchaseInvoice", obj(v)).await };
    let theirs = t
        .insert(
            "Asset",
            asset(
                s,
                json!({"asset_name": "Their press", "company": tr.b.to_string(), "asset_category": tr.machinery.to_string(), "purchase_date": "2024-04-01",
                       "gross_purchase_amount": "1000", "total_number_of_depreciations": 4}),
            ),
        )
        .await;
    let other = try_(invoice(s, by, "X-1", "2026-03-31", "100", Some(uid(&theirs)))).await;
    assert!(matches!(other, Err(ref e) if validation(e, "another company")), "{other:?}");
    let gone = machine(t, s, tr, "Old boiler", json!({})).await;
    let scrap = uid(&t.insert("AssetDisposal", json!({"asset": gone.to_string(), "disposal_type": "Scrap", "disposal_date": "2025-06-30"})).await);
    t.submit("AssetDisposal", scrap).await;
    let scrapped = try_(invoice(s, by, "X-2", "2026-03-31", "100", Some(gone))).await;
    assert!(matches!(scrapped, Err(ref e) if validation(e, "scrapped")), "{scrapped:?}");
    let done = machine(t, s, tr, "Spent", json!({"opening_accumulated_depreciation": "12000", "opening_number_of_booked_depreciations": 4})).await;
    let late = uid(&t.insert("PurchaseInvoice", invoice(s, by, "X-3", "2026-03-31", "100", Some(done))).await);
    let no_periods = t.k.submit(&t.admin, "PurchaseInvoice", late, None).await;
    assert!(matches!(no_periods, Err(ref e) if validation(e, "no depreciation periods left")), "{no_periods:?}");
    let buyer = t.user("buyer@acme.test", "Purchase User").await;
    let unseen = t.k.insert(&buyer, "PurchaseInvoice", obj(invoice(s, by, "X-4", "2026-03-31", "100", Some(done)))).await;
    assert!(matches!(unseen, Err(ref e) if validation(e, "fa_add_to_asset")), "a buyer who cannot read the asset: {unseen:?}");

    // A draft made by one invoice and added to by another.
    let first = bought(t, invoice(s, by, "Y-1", "2025-05-01", "8000", None)).await;
    let draft = uid(&t.find_one("Asset", json!({"purchase_invoice": first.to_string()})).await);
    let second = bought(t, invoice(s, by, "Y-2", "2025-05-02", "500", Some(draft))).await;
    let refused = t.k.cancel(&t.admin, "PurchaseInvoice", first, None).await;
    assert!(matches!(refused, Err(Error::Invalid(ref m)) if m.contains("also carries invoice")), "{refused:?}");
    let deleted = t.k.delete(&t.admin, "Asset", draft, None).await;
    assert!(deleted.is_err(), "the draft stays while its invoices stand: {deleted:?}");
    t.cancel("PurchaseInvoice", second).await;
    assert_eq!(dec(&t.get("Asset", draft).await["gross_purchase_amount"]), n("8000"), "taken back from the draft");
    let third = bought(t, invoice(s, by, "Y-3", "2025-05-03", "700", Some(draft))).await;
    t.submit("Asset", draft).await;
    let refused = t.k.cancel(&t.admin, "PurchaseInvoice", third, None).await;
    assert!(matches!(refused, Err(Error::Invalid(ref m)) if m.contains("are submitted")), "{refused:?}");
    let edit = t.k.update(&t.admin, "Asset", draft, obj(json!({"gross_purchase_amount": "1"})), None).await;
    assert!(edit.is_err(), "a person still cannot change an invoice-made cost: {edit:?}");

    // Added in service, then split: the cost was shared out.
    let pair = machine(t, s, tr, "Pair of pumps", json!({"asset_quantity": 2})).await;
    let added = bought(t, invoice(s, by, "Z-1", "2026-03-31", "1000", Some(pair))).await;
    t.k.run_action(&t.admin, "Asset", pair, "split_asset", json!({"split_qty": 1})).await.expect("split");
    let refused = t.k.cancel(&t.admin, "PurchaseInvoice", added, None).await;
    assert!(matches!(refused, Err(Error::Invalid(ref m)) if m.contains("was split after")), "{refused:?}");
}

/// Two invoices adding to the boiler at once: the second waits for the first; both rows, both amounts.
async fn two_invoices_at_once(t: &T, s: &Setup, by: &Buying, boiler: Uuid) {
    let cost = dec(&t.get("Asset", boiler).await["gross_purchase_amount"]);
    let one = uid(&t.insert("PurchaseInvoice", invoice(s, by, "W-1", "2026-03-31", "300", Some(boiler))).await);
    let two = uid(&t.insert("PurchaseInvoice", invoice(s, by, "W-2", "2026-03-31", "200", Some(boiler))).await);
    let mut first = t.k.db.tenant_tx(t.tenant).await.unwrap();
    t.k.submit_tx(&t.admin, &mut first, "PurchaseInvoice", one, None).await.expect("the first");
    let (k, admin) = (t.k.clone(), t.admin.clone());
    let other = tokio::spawn(async move { k.submit(&admin, "PurchaseInvoice", two, None).await });
    assert!(holds_up(&t.k, &mut first, &other).await, "the second waits for the boiler");
    first.commit().await.unwrap();
    other.await.unwrap().expect("the second");
    let x = t.get("Asset", boiler).await;
    assert_eq!(dec(&x["gross_purchase_amount"]), cost + n("500"));
    let mine: Vec<Value> = rows(&x, "additional_purchases").iter().map(|r| r["purchase_invoice"].clone()).collect();
    assert!(mine.contains(&json!(one.to_string())) && mine.contains(&json!(two.to_string())), "{mine:?}");
    assert_eq!(unbooked(&x, None), dec(&x["value_after_depreciation"]) - dec(&x["salvage_value"]));
}

fn repair(asset: Uuid, expenses: Uuid, extra: Value) -> Value {
    let mut v = json!({"asset": asset.to_string(), "failure_date": "2026-03-10", "description": "Spindle", "repair_status": "Completed", "completion_date": "2026-03-31",
                       "expense_account": expenses.to_string(),
                       "labour": [{"technician": "fixer@acme.test", "work_date": "2026-03-30", "hours": "2.5", "hourly_rate": "37.33"},
                                  {"technician": "helper@acme.test", "work_date": "2026-03-31", "hours": "1", "hourly_rate": "56.67"}]});
    for (k, x) in extra.as_object().unwrap() {
        v[k] = x.clone();
    }
    v
}

/// 2.5 hours at 37.33 is 93.325, 93.33 to the cent; with an hour at 56.67, 150.00 of labour.
async fn labour_is_costed_exactly(t: &T, s: &Setup, tr: &Trade) -> Uuid {
    let grinder = machine(t, s, tr, "Grinder", json!({})).await;
    let expenses = t.account(s.company, "Administrative Expenses").await;
    let draft = t.insert("AssetRepair", repair(grinder, expenses, json!({"repair_cost": "500", "capitalize_repair_cost": true}))).await;
    let labour: Vec<Decimal> = rows(&draft, "labour").iter().map(|r| dec(&r["amount"])).collect();
    assert_eq!(labour, [n("93.33"), n("56.67")]);
    assert_eq!(dec(&draft["labour_cost"]), n("150"));
    let rate =
        t.k.insert(
            &t.admin,
            "AssetRepair",
            obj(repair(grinder, expenses, json!({"labour": [{"technician": "a@acme.test", "hours": "1", "hourly_rate": "1.001"}]}))),
        )
        .await;
    assert!(matches!(rate, Err(ref e) if validation(e, "hourly_rate")), "{rate:?}");
    let future = (chrono::Utc::now().date_naive() + chrono::Duration::days(3)).to_string();
    let later = t
        .k
        .insert(&t.admin, "AssetRepair", obj(repair(grinder, expenses, json!({"labour": [{"technician": "a@acme.test", "work_date": future, "hours": "1"}]}))))
        .await;
    assert!(matches!(later, Err(ref e) if validation(e, "work_date")), "{later:?}");
    uid(&draft)
}

/// 500 of cost and 150 of labour, capitalized: 650 into the grinder, by one entry; cancelled, all back.
async fn a_capitalized_repair_carries_its_labour(t: &T, s: &Setup, fix: Uuid) {
    let grinder = linked(&t.get("AssetRepair", fix).await, "asset");
    let cost = dec(&t.get("Asset", grinder).await["total_asset_cost"]);
    t.submit("AssetRepair", fix).await;
    let done = t.get("AssetRepair", fix).await;
    assert_eq!(dec(&done["total_repair_cost"]), n("650"), "cost, parts and labour");
    let after = t.get("Asset", grinder).await;
    assert_eq!(dec(&after["total_asset_cost"]), cost + n("650"));
    assert_eq!(unbooked(&after, None), dec(&after["value_after_depreciation"]) - dec(&after["salvage_value"]));
    let plant = t.account(s.company, "Plant and Machinery").await;
    assert_eq!((t.gl_for(plant, &[fix]).await, t.postings(fix).await), (n("650"), 1));
    let p: HashMap<String, String> =
        [("company", s.company.to_string()), ("as_of", "2026-03-31".to_string())].into_iter().map(|(k, v)| (k.to_string(), v)).collect();
    let register = ferrum_domain::reports::run(&t.k, &t.admin, "fixed_asset_register", &p).await.expect("register");
    let line = register["rows"].as_array().unwrap().iter().find(|r| r["asset_id"] == json!(grinder.to_string())).cloned().expect("listed");
    assert_eq!(dec(&line["cost"]), cost + n("650"), "the register counts the same figure");
    t.cancel("AssetRepair", fix).await;
    assert_eq!(dec(&t.get("Asset", grinder).await["total_asset_cost"]), cost);
    assert_eq!(t.gl_for(plant, &[fix]).await, Decimal::ZERO);
}

async fn labour_alone_posts_nothing(t: &T, s: &Setup, tr: &Trade) {
    let lathe = machine(t, s, tr, "Small lathe", json!({})).await;
    let expenses = t.account(s.company, "Administrative Expenses").await;
    let fix = uid(&t.insert("AssetRepair", repair(lathe, expenses, json!({}))).await);
    t.submit("AssetRepair", fix).await;
    assert_eq!(dec(&t.get("AssetRepair", fix).await["total_repair_cost"]), n("150"));
    assert_eq!(t.postings(fix).await, 0, "labour that is not capitalized posts nothing");
}

async fn downtime_is_kept(t: &T, s: &Setup, tr: &Trade) {
    let press = machine(t, s, tr, "Small press", json!({})).await;
    let expenses = t.account(s.company, "Administrative Expenses").await;
    let down = t
        .insert(
            "AssetRepair",
            repair(press, expenses, json!({"repair_status": "Pending", "downtime_start": "2026-03-10T08:00:00Z", "downtime_end": "2026-03-10T14:30:00Z"})),
        )
        .await;
    assert_eq!(dec(&down["downtime_hours"]), n("6.5"));
    let backwards =
        t.k.insert(
            &t.admin,
            "AssetRepair",
            obj(repair(press, expenses, json!({"repair_status": "Pending", "downtime_start": "2026-03-10T14:30:00Z", "downtime_end": "2026-03-10T08:00:00Z"}))),
        )
        .await;
    assert!(matches!(backwards, Err(ref e) if validation(e, "back up before")), "{backwards:?}");
}

async fn erasure_finds_a_technician(t: &T) {
    let found = t.k.personal_data(&t.admin, "fixer@acme.test").await.expect("personal data");
    let repairs: Vec<&Value> = found["records"].as_array().unwrap().iter().filter(|r| r["entity"] == json!("AssetRepair")).collect();
    assert!(!repairs.is_empty(), "the repairs they worked on: {}", found["records"]);
    assert!(repairs.iter().all(|r| r["retained_because"] == json!("Maintenance and cost records")), "kept as cost records");
}

async fn auditor(t: &T) -> Ctx {
    t.k.install_packages(t.tenant, &["assets_audit".to_string()]).await.expect("the test's role");
    t.user("auditor@acme.test", "Asset Auditor").await
}

async fn register(t: &T, ctx: &Ctx, s: &Setup, pairs: &[(&str, &str)]) -> Result<Value, Error> {
    let mut p: HashMap<String, String> =
        [("company".to_string(), s.company.to_string()), ("as_of".to_string(), "2026-03-31".to_string())].into_iter().collect();
    p.extend(pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())));
    ferrum_domain::reports::run(&t.k, ctx, "fixed_asset_register", &p).await
}

/// Where an asset is, hidden from the auditor, is neither grouped nor filtered by for them.
async fn a_report_refuses_grouping_by_a_field_the_caller_cannot_read(t: &T, s: &Setup, auditor: &Ctx) {
    let location = s.location.to_string();
    for pairs in [vec![("group_by", "Location")], vec![("location", location.as_str())]] {
        let r = register(t, auditor, s, &pairs).await;
        assert!(matches!(r, Err(Error::Forbidden(_))), "{pairs:?} for a caller who cannot read it: {r:?}");
        register(t, &t.admin, s, &pairs).await.unwrap_or_else(|e| panic!("{pairs:?} for the manager: {e:?}"));
    }
    register(t, auditor, s, &[("group_by", "Asset Category")]).await.expect("a readable grouping");
}

async fn a_report_leaves_out_columns_the_caller_cannot_read(t: &T, s: &Setup, auditor: &Ctx) {
    let names = |r: &Value| r["columns"].as_array().unwrap().iter().map(|c| c["name"].as_str().unwrap().to_string()).collect::<Vec<_>>();
    let theirs = register(t, auditor, s, &[]).await.expect("the register");
    assert!(
        !names(&theirs).contains(&"location".to_string())
            && !names(&theirs).contains(&"custodian".to_string())
            && names(&theirs).contains(&"asset_name".to_string()),
        "{theirs}"
    );
    assert!(theirs["rows"].as_array().unwrap().iter().all(|r| r.get("location").is_none() && r.get("custodian").is_none()), "no value of a column left out");
    let mine = register(t, &t.admin, s, &[]).await.expect("the register");
    assert!(names(&mine).contains(&"location".to_string()) && names(&mine).contains(&"custodian".to_string()), "{mine}");
}

/// A person sees in the reports only the assets their rights let them read: an Asset User, the assets in their custody.
async fn a_report_lists_only_the_assets_the_caller_may_read(t: &T, s: &Setup) {
    let custody = t.user("custody@acme.test", "Asset User").await;
    let mine = uid(&t
        .insert(
            "Asset",
            asset(
                s,
                json!({"asset_name": "Projector", "purchase_date": "2024-04-01", "gross_purchase_amount": "600", "depreciation_start_date": "2025-03-31"}),
            ),
        )
        .await);
    t.submit("Asset", mine).await;
    let other = uid(&t
        .insert(
            "Asset",
            asset(s, json!({"asset_name": "Screen", "purchase_date": "2024-04-01", "gross_purchase_amount": "600", "depreciation_start_date": "2025-03-31"})),
        )
        .await);
    t.submit("Asset", other).await;
    let issue = uid(&t
        .insert(
            "AssetMovement",
            json!({"company": s.company.to_string(), "purpose": "Issue", "transaction_date": "2024-05-01", "assets": [{"asset": mine.to_string(), "to_custodian": "custody@acme.test"}]}),
        )
        .await);
    t.submit("AssetMovement", issue).await;
    let ids = |r: &Value| r["rows"].as_array().unwrap().iter().filter_map(|x| x["asset_id"].as_str().map(str::to_string)).collect::<Vec<_>>();
    let theirs = register(t, &custody, s, &[]).await.expect("the register, for the custodian");
    assert_eq!(ids(&theirs), vec![mine.to_string()], "only the asset in their custody: {theirs}");
    let all = register(t, &t.admin, s, &[]).await.expect("the register, for the manager");
    assert!(ids(&all).len() > 1, "the manager's run of the same parameters lists more");
    let schedule = |ctx: &Ctx| {
        let p: HashMap<String, String> =
            [("company", s.company.to_string()), ("asset", other.to_string()), ("from_date", "2019-01-01".into()), ("to_date", "2030-12-31".into())]
                .into_iter()
                .map(|(k, v)| (k.to_string(), v))
                .collect();
        let ctx = ctx.clone();
        async move { ferrum_domain::reports::run(&t.k, &ctx, "asset_depreciation_schedule", &p).await }
    };
    let not_theirs = schedule(&custody).await.expect("the schedule report");
    assert!(not_theirs["rows"].as_array().unwrap().is_empty(), "no row of an asset that is not theirs: {not_theirs}");
    assert!(!schedule(&t.admin).await.expect("the schedule report")["rows"].as_array().unwrap().is_empty(), "the manager sees its rows");
}

// assets-interapp: every posting and reversal goes through ERP's ledger operations (`accounting.company.post_entry`,
// `reverse_entries`) with Assets's own key; ERP's code is not compiled into the app.

/// The receipts of Assets's calls of `capability` whose key starts `assets:{prefix}`: (key, result).
async fn receipts(t: &T, capability: &str, prefix: &str) -> Vec<(String, Value)> {
    let mut tx = t.k.db.tenant_tx(t.tenant).await.unwrap();
    sqlx::query_as("select effect_key, result from logic_effect where tenant_id = $1 and capability = $2 and starts_with(effect_key, $3) order by effect_key")
        .bind(t.tenant)
        .bind(capability)
        .bind(format!("assets:{prefix}"))
        .fetch_all(&mut *tx)
        .await
        .unwrap()
}

/// Debit minus credit on `account` in the common books (entries of no finance book), from every source.
async fn common_balance(t: &T, account: Uuid) -> Decimal {
    let mut tx = t.k.db.tenant_tx(t.tenant).await.unwrap();
    sqlx::query_scalar(
        "select coalesce(sum(l.debit - l.credit), 0) from journal_line l join journal_entry e on e.tenant_id = l.tenant_id and e.id = l.entry_id \
         where l.tenant_id = $1 and l.account_id = $2 and e.finance_book_id is null",
    )
    .bind(t.tenant)
    .bind(account)
    .fetch_one(&mut *tx)
    .await
    .unwrap()
}

/// Entries (originals and reversals) a record has in the ledger.
async fn all_entries(t: &T, source: Uuid) -> i64 {
    let mut tx = t.k.db.tenant_tx(t.tenant).await.unwrap();
    sqlx::query_scalar("select count(*) from journal_entry where tenant_id = $1 and source_id = $2")
        .bind(t.tenant)
        .bind(source)
        .fetch_one(&mut *tx)
        .await
        .unwrap()
}

/// What a record's entries left on each account they touched, by company.
async fn left_by_account(t: &T, source: Uuid) -> Vec<(Uuid, Uuid, Decimal)> {
    let mut tx = t.k.db.tenant_tx(t.tenant).await.unwrap();
    sqlx::query_as(
        "select e.company_id, l.account_id, sum(l.debit - l.credit) from journal_line l join journal_entry e on e.tenant_id = l.tenant_id and e.id = l.entry_id \
         where l.tenant_id = $1 and e.source_id = $2 group by e.company_id, l.account_id order by 1, 2",
    )
    .bind(t.tenant)
    .bind(source)
    .fetch_all(&mut *tx)
    .await
    .unwrap()
}

fn with_tax_book(s: &Setup) -> Value {
    json!({"finance_books": [{"finance_book": s.tax.to_string(), "total_number_of_depreciations": 3, "depreciation_start_date": "2023-12-31"}]})
}

async fn the_ledger_is_reached_through_erps_operations(t: &T, s: &Setup, tr: &Trade) {
    const POST: &str = "accounting.company.post_entry";
    const REVERSE: &str = "accounting.company.reverse_entries";
    let m = machine(t, s, tr, "Planer", with_tax_book(s)).await;
    let fixed = t.account(s.company, "Plant and Machinery").await;
    let expenses = t.account(s.company, "Administrative Expenses").await;

    // (a) +500.00 in the tax book alone: one call of ERP's operation, one entry in that book, the common books unmoved.
    let common_before = common_balance(t, fixed).await;
    let adj = uid(&t
        .insert(
            "AssetValueAdjustment",
            json!({"asset": m.to_string(), "finance_book": s.tax.to_string(), "adjustment_date": "2023-06-30", "new_asset_value": "12500",
                   "difference_account": expenses.to_string()}),
        )
        .await);
    t.submit("AssetValueAdjustment", adj).await;
    assert_eq!(dec(&t.get("AssetValueAdjustment", adj).await["difference_amount"]), n("500"));
    let posted = receipts(t, POST, &format!("post:{adj}:")).await;
    assert_eq!(posted.iter().map(|r| r.0.clone()).collect::<Vec<_>>(), vec![format!("assets:post:{adj}:{}", s.tax)], "one call, Assets's key");
    let mut tx = t.k.db.tenant_tx(t.tenant).await.unwrap();
    let entries: Vec<(Option<Uuid>, Decimal)> =
        sqlx::query_as("select finance_book_id, total_debit from journal_entry where tenant_id = $1 and source_id = $2")
            .bind(t.tenant)
            .bind(adj)
            .fetch_all(&mut *tx)
            .await
            .unwrap();
    drop(tx);
    assert_eq!(entries, vec![(Some(s.tax), n("500"))], "one entry, in the tax book");
    assert_eq!(common_balance(t, fixed).await, common_before, "the common books did not move");
    t.balanced(s.company, Some(s.tax)).await;

    // (b) The cancel reverses it once, through ERP's operation, in the company it was posted in.
    t.cancel("AssetValueAdjustment", adj).await;
    let reversed = receipts(t, REVERSE, &format!("reverse:{adj}:")).await;
    assert_eq!(reversed.len(), 1, "{reversed:?}");
    assert_eq!(reversed[0].0, format!("assets:reverse:{adj}:{}", s.company));
    assert_eq!(reversed[0].1["reversed"], json!(1), "{reversed:?}");
    assert_eq!(all_entries(t, adj).await, 2, "the entry and its reversal");
    assert_eq!(t.gl_for(fixed, &[adj]).await, Decimal::ZERO, "netting to nothing");
    assert_eq!(t.postings(adj).await, 1, "the reversal names its original");
    t.balanced(s.company, Some(s.tax)).await;

    // (c) A transfer posts in both companies and in the tax book of each; its cancel reverses all of it, asked once
    // per company.
    let before_a = common_balance(t, fixed).await;
    let d = uid(&t.insert("AssetDisposal", transfer(s, tr, m, "2025-06-30")).await);
    t.submit("AssetDisposal", d).await;
    let posted: Vec<String> = receipts(t, POST, &format!("post:{d}:")).await.into_iter().map(|r| r.0).collect();
    let mut want = vec![
        format!("assets:post:{d}:in:common"),
        format!("assets:post:{d}:in:{}", s.tax),
        format!("assets:post:{d}:out:common"),
        format!("assets:post:{d}:out:{}", s.tax),
    ];
    want.sort();
    assert_eq!(posted, want, "one call per entry, each with its key");
    let made = t.postings(d).await;
    assert_eq!(made, 4, "the common entry and the book's own, in each company");
    let touched = left_by_account(t, d).await;
    assert!(touched.iter().any(|r| r.0 == s.company) && touched.iter().any(|r| r.0 == tr.b), "{touched:?}");
    t.cancel("AssetDisposal", d).await;
    let reversed = receipts(t, REVERSE, &format!("reverse:{d}:")).await;
    let mut keys: Vec<String> = reversed.iter().map(|r| r.0.clone()).collect();
    let mut want = vec![format!("assets:reverse:{d}:{}", s.company), format!("assets:reverse:{d}:{}", tr.b)];
    keys.sort();
    want.sort();
    assert_eq!(keys, want, "asked once per company");
    let total: i64 = reversed.iter().map(|r| r.1["reversed"].as_i64().unwrap_or(0)).sum();
    assert_eq!(total, made, "every entry the transfer posted is reversed, once");
    let left = left_by_account(t, d).await;
    assert_eq!(left.len(), touched.len(), "{left:?}");
    assert!(left.iter().all(|r| r.2.is_zero()), "every account both companies' entries touched is back where it was: {left:?}");
    assert_eq!(common_balance(t, fixed).await, before_a);
    for co in [s.company, tr.b] {
        t.balanced(co, None).await;
        t.balanced(co, Some(s.tax)).await;
    }
}

/// ERP's refusal stops the submit in ERP's words, and nothing of it stays.
async fn a_posting_erp_refuses_stops_the_submit_with_erps_words(t: &T, s: &Setup, tr: &Trade) {
    let m = machine(t, s, tr, "Shaper", with_tax_book(s)).await;
    // Assets checks the account is a ledger account of the asset's company; ERP alone refuses a receivable account in a
    // finance book's own entry.
    let receivable = linked(&t.get("Company", s.company).await, "default_receivable_account");
    let adj = uid(&t
        .insert(
            "AssetValueAdjustment",
            json!({"asset": m.to_string(), "finance_book": s.tax.to_string(), "adjustment_date": "2023-06-30", "new_asset_value": "12500",
                   "difference_account": receivable.to_string()}),
        )
        .await);
    let refused = t.k.submit(&t.admin, "AssetValueAdjustment", adj, None).await;
    assert!(matches!(refused, Err(ref e) if format!("{e:?}").contains("a finance book's entry has no receivable, payable or party line")), "{refused:?}");
    assert_eq!(t.get("AssetValueAdjustment", adj).await["docstatus"], json!(0), "it stays a draft");
    assert_eq!(all_entries(t, adj).await, 0, "no entry");
    assert!(receipts(t, "accounting.company.post_entry", &format!("post:{adj}:")).await.is_empty(), "no receipt");
}

/// A person, even the administrator, cannot post for Assets's records through ERP's operation.
async fn a_person_cannot_post_for_assets_directly(t: &T, s: &Setup, tr: &Trade) {
    let m = machine(t, s, tr, "Jig", json!({})).await;
    let fixed = t.account(s.company, "Plant and Machinery").await;
    let lines = json!([{"account": fixed.to_string(), "debit": "1"}, {"account": tr.owed.to_string(), "credit": "1"}]).to_string();
    let r =
        t.k.run_action(
            &t.admin,
            "Company",
            s.company,
            "post_entry",
            json!({"posting_date": "2025-06-30", "source_entity": "Asset", "source_id": m.to_string(), "lines": lines}),
        )
        .await;
    assert!(matches!(r, Err(ref e) if e.code() == "forbidden"), "{r:?}");
    assert_eq!(all_entries(t, m).await, 0, "nothing posted");
}
