//! Assets: fixed assets with categories, depreciation schedules posted to the ledger, movements
//! and custody, value adjustments, repairs, maintenance plans, sale and scrapping, and
//! capitalization from purchase invoices.
//!
//! An `Asset` is submitted with its depreciation schedule; `maintenance` books the rows that fall
//! due (each as a submitted depreciation journal entry), and every document that changes the
//! asset's value (value adjustments, capitalized repairs, disposals) first books the depreciation
//! due by its date and then re-plans the rest of the schedule. The asset's figures (cost,
//! accumulated depreciation, net book value, status) are always recomputed from those documents,
//! never accumulated, so they cannot drift.

mod asset;
mod disposal;
mod keys;
mod ledger;
mod maintenance;
mod movement;
pub mod ops;
mod periodic;
mod purchase;
mod reports;
pub mod schedule;
mod setup;
mod value;
mod verification;

use ferrum_domain::reports::ReportSource;
use ferrum_domain::util::{d, s};
use ferrum_kernel::{Ctx, Doc, Error, HookRegistry, Kernel, Result};
use serde_json::Value;
use std::sync::Arc;

/// Registers this package's document hooks. Hooks on platform entities (company, item, invoices,
/// journal entries) run after the platform's own and do nothing where the package is not installed.
pub fn register(h: &mut HookRegistry) {
    h.register("Company", Arc::new(setup::CompanyHook))
        .register("Item", Arc::new(setup::ItemHook))
        .register("AssetCategory", Arc::new(setup::CategoryHook))
        .register("DepreciationTable", Arc::new(setup::TableHook))
        .register("Location", Arc::new(setup::LocationHook))
        .register("Asset", Arc::new(asset::AssetHook))
        .register("PurchaseInvoice", Arc::new(purchase::PurchaseInvoiceHook))
        .register("AssetMovement", Arc::new(movement::MovementHook))
        .register("AssetVerification", Arc::new(verification::VerificationHook))
        .register("AssetValueAdjustment", Arc::new(value::AdjustmentHook))
        .register("AssetRepair", Arc::new(value::RepairHook))
        .register("AssetMaintenance", Arc::new(maintenance::PlanHook))
        .register("AssetMaintenanceLog", Arc::new(maintenance::LogHook))
        .register("AssetDisposal", Arc::new(disposal::DisposalHook))
        .register("SalesInvoice", Arc::new(disposal::SalesInvoiceHook))
        .register("JournalEntry", Arc::new(disposal::JournalEntryGuard))
        .register("Device", Arc::new(ops::OpsHook))
        .register("EquipmentLockout", Arc::new(ops::OpsHook))
        .register("MaintenanceRequest", Arc::new(ops::OpsHook));
    let site: Arc<dyn ferrum_kernel::Site> = Arc::new(ops::MaintenanceSite);
    keys::remember(&site, h.vault());
    h.add_site("assets_ops", site);
}

/// The manifest of the connector app with Operations (`connectors/ops/app.yaml`): its package is
/// `assets_ops`, its code this crate's. It ships with Assets.
pub const CONNECTOR_MANIFEST: &str = include_str!("../connectors/ops/app.yaml");

/// The manifest of the add-on with one country's depreciation tables as records (`addons/us/app.yaml`):
/// a data-only package, `assets_us`, listed by the platform beside the app.
pub const US_TABLES_MANIFEST: &str = include_str!("../addons/us/app.yaml");

/// This package's reports.
pub fn reports() -> Vec<Arc<dyn ReportSource>> {
    vec![Arc::new(reports::AssetReports)]
}

/// Periodic upkeep: every minute, on one replica at a time (advisory lock); idempotent and cheap.
/// Books the depreciation that fell due (up to the workspace's today) and opens the maintenance
/// tasks that came due, notifying their assignees.
pub async fn maintenance(k: &Kernel, tenant: uuid::Uuid) -> Result<()> {
    periodic::run(k, tenant).await?;
    ops::watch(k, tenant).await
}

/// Whether the workspace has this package (hooks on platform entities run for every workspace).
pub(crate) fn installed(ctx: &Ctx) -> bool {
    ctx.schema.entity("Asset").is_some()
}

/// A whole-number field (missing or empty reads as 0).
pub(crate) fn int(doc: &Doc, k: &str) -> i64 {
    doc.get(k).and_then(Value::as_i64).unwrap_or(0)
}

/// An error naming a document by its number (or its id while it has none).
pub(crate) fn named(doc: &Doc) -> String {
    s(doc, "number").or_else(|| s(doc, "id")).unwrap_or_default().to_string()
}

/// Rejects a decimal with more places than the currency allows (amounts are stored exactly).
pub(crate) fn check_places(doc: &Doc, field: &str, precision: u32) -> Result<()> {
    let v = d(doc, field);
    if v.normalize().scale() > precision {
        return Err(Error::field(field, format!("use at most {precision} decimal places")));
    }
    Ok(())
}

include!(concat!(env!("OUT_DIR"), "/packages.rs"));
include!(concat!(env!("OUT_DIR"), "/ui.rs"));

/// This app's manifest (`app.yaml`).
pub const MANIFEST: &str = include_str!("../app.yaml");

/// This app's metadata packages, embedded at build time.
pub fn packages() -> std::result::Result<Vec<ferrum_meta::Package>, ferrum_meta::MetaError> {
    ferrum_meta::catalog::load_embedded(EMBEDDED)
}

#[cfg(test)]
mod tests {
    use super::{MANIFEST, UI, US_TABLES_MANIFEST};

    #[test]
    fn the_tables_add_on_is_a_manifest_the_platform_takes() {
        let m = ferrum_apps::AppManifest::parse(US_TABLES_MANIFEST).expect("addons/us/app.yaml");
        assert_eq!((m.packages.clone(), m.parent.as_deref()), (vec!["assets_us".to_string()], Some("assets")));
        assert!(super::packages().expect("app packages").iter().any(|p| p.name() == "assets_us"), "the package ships in the crate");
    }

    #[test]
    fn packages_form_a_valid_catalog_with_the_platform() {
        let mut pkgs = ferrum_domain::packages().expect("platform packages");
        pkgs.extend(ferrum_app_erp::packages().expect("ERP's packages"));
        pkgs.extend(ferrum_ops::packages().expect("Operations' packages"));
        pkgs.extend(super::packages().expect("app packages parse"));
        let cat = ferrum_meta::Catalog::from_packages(pkgs).expect("they validate together");
        let all: Vec<String> = cat.packages().map(|p| p.name().to_string()).collect();
        ferrum_meta::effective::build(&cat, &all, &[], 1).expect("effective schema with every package");
    }

    #[test]
    fn every_operation_is_classified_for_agents() {
        use ferrum_meta::agents::Decides;
        let mut pkgs = ferrum_domain::packages().expect("platform packages");
        pkgs.extend(ferrum_app_erp::packages().expect("ERP's packages"));
        pkgs.extend(ferrum_ops::packages().expect("Operations' packages"));
        pkgs.extend(super::packages().expect("app packages parse"));
        let cat = ferrum_meta::Catalog::from_packages(pkgs).expect("they validate together");
        let all: Vec<String> = cat.packages().map(|p| p.name().to_string()).collect();
        let schema = ferrum_meta::effective::build(&cat, &all, &[], 1).expect("effective schema with every package");
        let entity = |name: &str| schema.entity(name).unwrap_or_else(|| panic!("{name} is an entity")).def.clone();
        for name in [
            "Location",
            "AssetCategory",
            "Asset",
            "AssetMovement",
            "AssetVerification",
            "AssetValueAdjustment",
            "AssetRepair",
            "AssetMaintenance",
            "AssetMaintenanceLog",
            "AssetDisposal",
            "FailureCode",
            "AssetMeter",
            "ConditionRule",
            "MaintenanceRequest",
            "EquipmentLockout",
            "CalibrationRecord",
        ] {
            assert!(entity(name).agent.is_some(), "{name} says what an agent's change of it moves and decides");
        }
        for (on, action) in
            [("Asset", "split_asset"), ("Asset", "update_details"), ("AssetDisposal", "make_sales_invoice"), ("Company", "setup_asset_accounts")]
        {
            let def = entity(on);
            let a = def.actions.iter().find(|a| a.name == action).unwrap_or_else(|| panic!("{on}.{action} is an action"));
            assert!(a.contract.as_ref().and_then(|c| c.agent.as_ref()).is_some(), "{on}.{action} says what an agent's call moves and decides");
        }
        // Postings, disposals, transfers and a safety lock are a person's decision: opening one to agents fails here.
        for name in ["Asset", "AssetValueAdjustment", "AssetDisposal", "EquipmentLockout"] {
            assert_eq!(entity(name).agent.and_then(|a| a.decides), Some(Decides::All(true)), "{name} is a person's decision");
        }
    }

    #[test]
    fn the_interface_is_a_release_the_platform_takes() {
        let m = ferrum_apps::AppManifest::parse(MANIFEST).expect("app.yaml");
        assert_eq!(m.routes(), vec![("assets".to_string(), vec![])]);
        let files = UI.iter().map(|(p, b)| (p.to_string(), b.to_vec())).collect();
        let ui = ferrum_apps::ui::prepare("assets", files).expect("ui/dist is an interface release");
        assert!(UI.iter().any(|(p, _)| *p == "index.html") && !UI.iter().any(|(p, _)| p.starts_with('.')), "{}", ui.digest);
    }
}
