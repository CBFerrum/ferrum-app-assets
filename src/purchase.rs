//! Capitalization from purchase invoices: a line marked "is fixed asset" is booked to its
//! category's fixed asset account (or capital work in progress), and submitting the invoice drafts
//! the assets — one per unit, or one grouped asset when the category says so — carrying the
//! line's amount exactly. Cancelling the invoice removes the drafts and is refused while any of
//! its assets is submitted.

use crate::asset;
use crate::installed;
use crate::schedule::spread;
use crate::setup;
use async_trait::async_trait;
use ferrum_domain::util::{b, company, d, elevated, get, id, money, rows, set};
use ferrum_kernel::{Doc, DocHook, Error, FieldError, HookCtx, Result};
use rust_decimal::Decimal;
use rust_decimal::prelude::ToPrimitive;
use serde_json::{Value, json};
use std::collections::HashMap;
use uuid::Uuid;

/// Units one invoice line may turn into separate assets (beyond that, group them).
const MAX_UNITS: i64 = 1000;

pub struct PurchaseInvoiceHook;

/// Why a line may not add to asset `a`, if it may not: the asset is read with the caller's own
/// rights, and must be the invoice's company's, a draft or in service.
async fn adds_to(hc: &mut HookCtx<'_>, doc: &Doc, a: Uuid) -> Result<Option<FieldError>> {
    let target = match hc.kernel.get_tx(hc.ctx, hc.tx, "Asset", a, false).await {
        Ok(t) => t,
        Err(Error::NotFound(_) | Error::Forbidden(_)) => return Ok(Some(FieldError::new("fa_add_to_asset", "not found"))),
        Err(e) => return Err(e),
    };
    if id(&target, "company") != id(doc, "company") {
        return Ok(Some(FieldError::new("fa_add_to_asset", "is an asset of another company")));
    }
    if target.get("docstatus").and_then(Value::as_i64) == Some(0) {
        // Its first invoice made it, and moves what the others add out of capital work in progress.
        return Ok(id(&target, "purchase_invoice")
            .is_none()
            .then(|| FieldError::new("fa_add_to_asset", "a draft collects invoices only when its first invoice made it")));
    }
    match asset::in_service(&target) {
        Ok(()) => Ok(None),
        Err(Error::Validation(f)) => Ok(Some(FieldError::new("fa_add_to_asset", f.first().map(|x| x.message.clone()).unwrap_or_default()))),
        Err(e) => Err(e),
    }
}

#[async_trait]
impl DocHook for PurchaseInvoiceHook {
    /// Runs after the platform priced the invoice: marks lines of fixed asset items and books them
    /// to the category's account (CWIP when the category uses it).
    async fn before_validate(&self, hc: &mut HookCtx<'_>, doc: &mut Doc) -> Result<()> {
        if !installed(hc.ctx) || doc.get("docstatus").and_then(Value::as_i64).unwrap_or(0) != 0 {
            return Ok(());
        }
        let Some(cid) = id(doc, "company") else { return Ok(()) };
        let mut items = rows(doc, "items");
        let mut cache: HashMap<Uuid, Doc> = HashMap::new();
        for r in items.iter_mut() {
            let Some(item) = id(r, "item") else { continue };
            if let std::collections::hash_map::Entry::Vacant(e) = cache.entry(item) {
                e.insert(get(hc.kernel, hc.ctx, hc.tx, "Item", item).await?);
            }
            let it = &cache[&item];
            // A line that adds to an asset: its category, and once the asset is in service its own
            // fixed asset account (the invoice's posting is then the whole of it).
            if let Some(a) = id(r, "fa_add_to_asset") {
                let target = get(hc.kernel, hc.ctx, hc.tx, "Asset", a).await?;
                set(r, "fa_is_fixed_asset", true);
                set(r, "fa_asset_category", target.get("asset_category").cloned().unwrap_or(Value::Null));
                if target.get("docstatus").and_then(Value::as_i64) == Some(1)
                    && let Some(acc) = id(&target, "fixed_asset_account")
                {
                    set(r, "expense_account", acc.to_string());
                    continue;
                }
            }
            if b(it, "fa_is_fixed_asset") {
                set(r, "fa_is_fixed_asset", true);
                if id(r, "fa_asset_category").is_none()
                    && let Some(c) = id(it, "fa_asset_category")
                {
                    set(r, "fa_asset_category", c.to_string());
                }
            }
            if !b(r, "fa_is_fixed_asset") {
                continue;
            }
            let Some(category) = id(r, "fa_asset_category") else { continue };
            let (cat, accounts) = setup::accounts(hc.kernel, hc.ctx, hc.tx, category, cid).await?;
            let account = if b(&cat, "enable_cwip_accounting") { accounts.cwip()? } else { accounts.fixed_asset };
            set(r, "expense_account", account.to_string());
        }
        set(doc, "items", Value::Array(items.into_iter().map(Value::Object).collect()));
        Ok(())
    }

    async fn validate(&self, hc: &mut HookCtx<'_>, doc: &Doc) -> Result<()> {
        if !installed(hc.ctx) {
            return Ok(());
        }
        let mut errors = Vec::new();
        for (i, r) in rows(doc, "items").iter().enumerate() {
            if !b(r, "fa_is_fixed_asset") {
                continue;
            }
            if b(doc, "is_return") {
                errors.push(
                    FieldError::new("fa_is_fixed_asset", "fixed assets are not returned with a debit note: cancel the invoice, or dispose of the asset")
                        .in_row("items", i),
                );
                continue;
            }
            if let Some(item) = id(r, "item") {
                let it = get(hc.kernel, hc.ctx, hc.tx, "Item", item).await?;
                if !b(&it, "fa_is_fixed_asset") || b(&it, "is_stock_item") {
                    errors.push(FieldError::new("item", "only fixed asset items (not stock items) can be bought as assets").in_row("items", i));
                }
            }
            if let Some(a) = id(r, "fa_add_to_asset") {
                if let Some(e) = adds_to(hc, doc, a).await? {
                    errors.push(e.in_row("items", i));
                }
                continue;
            }
            let qty = d(r, "qty");
            if qty <= Decimal::ZERO || !qty.fract().is_zero() {
                errors.push(FieldError::new("qty", "assets are bought in whole units").in_row("items", i));
            } else if qty > Decimal::from(MAX_UNITS) {
                errors.push(FieldError::new("qty", format!("more than {MAX_UNITS} units: use a category that groups assets")).in_row("items", i));
            }
        }
        if errors.is_empty() { Ok(()) } else { Err(Error::Validation(errors)) }
    }

    async fn on_submit(&self, hc: &mut HookCtx<'_>, doc: &Doc) -> Result<()> {
        if !installed(hc.ctx) {
            return Ok(());
        }
        let pi = id(doc, "id").ok_or_else(|| Error::internal("invoice without id"))?;
        let cid = id(doc, "company").ok_or_else(|| Error::field("company", "is required"))?;
        let co = company(hc.kernel, hc.ctx, hc.tx, cid).await?;
        let engine = elevated(hc.ctx);
        for r in rows(doc, "items").iter().filter(|r| b(r, "fa_is_fixed_asset")) {
            if let Some(a) = id(r, "fa_add_to_asset") {
                asset::add_purchase(hc.kernel, hc.ctx, hc.tx, a, doc, r, co.precision).await?;
                continue;
            }
            let category = id(r, "fa_asset_category").ok_or_else(|| Error::field("fa_asset_category", "is required"))?;
            let cat = get(hc.kernel, hc.ctx, hc.tx, "AssetCategory", category).await?;
            let qty = d(r, "qty");
            let amount = d(r, "base_net_amount");
            let grouped = b(&cat, "group_assets");
            let whole = qty.trunc().to_i64().unwrap_or(1).max(1);
            let units = if grouped { 1 } else { whole as usize };
            // One asset per unit carries an equal share; the last absorbs the rounding.
            let shares = spread(amount, &vec![Decimal::ONE; units], co.precision);
            for share in shares {
                let input = json!({
                    "asset_name": r.get("item_name"), "item": r.get("item"), "asset_category": category.to_string(), "company": cid.to_string(),
                    "location": r.get("fa_asset_location"), "cost_center": r.get("cost_center"), "purchase_date": doc.get("posting_date"),
                    "available_for_use_date": doc.get("posting_date"), "gross_purchase_amount": money(share),
                    "asset_quantity": if grouped { whole } else { 1 },
                    "purchase_invoice": pi.to_string(), "purchase_invoice_item": r.get("id"),
                });
                let Value::Object(input) = input else { continue };
                hc.kernel.insert_tx(&engine, hc.tx, "Asset", input).await?;
            }
        }
        Ok(())
    }

    async fn before_cancel(&self, hc: &mut HookCtx<'_>, doc: &Doc) -> Result<()> {
        if !installed(hc.ctx) {
            return Ok(());
        }
        let pi = id(doc, "id").ok_or_else(|| Error::internal("invoice without id"))?;
        let live: Vec<String> = sqlx::query_scalar(
            "select coalesce(number, id::text) from e_asset where tenant_id = $1 and purchase_invoice = $2 and docstatus = 1 order by number limit 5",
        )
        .bind(hc.ctx.tenant)
        .bind(pi)
        .fetch_all(&mut **hc.tx)
        .await?;
        if !live.is_empty() {
            return Err(Error::invalid(format!("assets made from this invoice are submitted ({}); cancel them first", live.join(", "))));
        }
        // A draft it made that carries later invoices' lines goes only once they are taken back.
        let carrying: Option<(String, String)> = sqlx::query_as(
            "select coalesce(a.number, a.id::text), coalesce(i.number, i.id::text) from e_asset a join e_asset__additional_purchases p on p.tenant_id = a.tenant_id              and p.parent_id = a.id join e_purchase_invoice i on i.tenant_id = p.tenant_id and i.id = p.purchase_invoice              where a.tenant_id = $1 and a.purchase_invoice = $2 and a.docstatus = 0 and p.purchase_invoice <> $2 limit 1",
        )
        .bind(hc.ctx.tenant)
        .bind(pi)
        .fetch_optional(&mut **hc.tx)
        .await?;
        if let Some((asset, invoice)) = carrying {
            return Err(Error::invalid(format!("asset {asset} also carries invoice {invoice}; cancel that first")));
        }
        // Its lines added to assets: taken back from a draft, or from an asset in service while the
        // cost they added is still the asset's alone (no split since).
        let added: Vec<(String, i64, bool, i64, i64)> = sqlx::query_as(
            "select coalesce(a.number, a.id::text), a.docstatus::int8, coalesce(p.in_service, false), coalesce(p.units_then, 0)::int8, coalesce(a.asset_quantity, 0)::int8              from e_asset__additional_purchases p join e_asset a on a.tenant_id = p.tenant_id and a.id = p.parent_id              where p.tenant_id = $1 and p.purchase_invoice = $2",
        )
        .bind(hc.ctx.tenant)
        .bind(pi)
        .fetch_all(&mut **hc.tx)
        .await?;
        for (asset, docstatus, in_service, units_then, units) in added {
            if docstatus == 1 && !in_service {
                return Err(Error::invalid(format!("assets carrying this invoice are submitted ({asset}); cancel them first")));
            }
            if docstatus == 1 && units_then != units {
                return Err(Error::invalid(format!("asset {asset} was split after this line was added")));
            }
        }
        Ok(())
    }

    async fn on_cancel(&self, hc: &mut HookCtx<'_>, doc: &Doc) -> Result<()> {
        if !installed(hc.ctx) {
            return Ok(());
        }
        let pi = id(doc, "id").ok_or_else(|| Error::internal("invoice without id"))?;
        let carrying: Vec<Uuid> = sqlx::query_scalar(
            "select distinct parent_id from e_asset__additional_purchases where tenant_id = $1 and purchase_invoice = $2 order by parent_id",
        )
        .bind(hc.ctx.tenant)
        .bind(pi)
        .fetch_all(&mut **hc.tx)
        .await?;
        if !carrying.is_empty() {
            let co = company(hc.kernel, hc.ctx, hc.tx, id(doc, "company").unwrap_or_default()).await?;
            for a in carrying {
                asset::take_purchase(hc.kernel, hc.ctx, hc.tx, a, pi, co.precision).await?;
            }
        }
        let drafts: Vec<Uuid> = sqlx::query_scalar("select id from e_asset where tenant_id = $1 and purchase_invoice = $2 and docstatus = 0")
            .bind(hc.ctx.tenant)
            .bind(pi)
            .fetch_all(&mut **hc.tx)
            .await?;
        let engine = elevated(hc.ctx);
        for asset in drafts {
            hc.kernel.delete_tx(&engine, hc.tx, "Asset", asset, None).await?;
        }
        Ok(())
    }
}
