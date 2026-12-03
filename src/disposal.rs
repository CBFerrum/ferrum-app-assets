//! Disposal. Scrapping writes the asset off when the disposal is submitted. Selling goes through
//! a sales invoice made by the disposal's action: its line is credited to the asset's fixed asset
//! account, and submitting the invoice submits the disposal, which books the depreciation due by
//! the sale date and the gain or loss. Cancelling the invoice cancels the disposal, which reverses
//! its entries and puts the asset's schedule back.
//!
//! The disposal entry closes the asset out of the books: debit accumulated depreciation (opening
//! included), credit the fixed asset account with the cost not already credited by the invoice,
//! and the difference — proceeds less net book value — to the gain/loss account.

use crate::asset::{self, day, in_service};
use crate::ledger::{self, Entry, Line};
use crate::setup;
use crate::{check_places, installed, int, named, schedule};
use async_trait::async_trait;
use ferrum_domain::flow::create_for_user;
use ferrum_domain::flow::created;
use ferrum_domain::util::{b, company, d, elevated, get, id, money, rows, s, set, sys};
use ferrum_kernel::{Doc, DocHook, Error, FieldError, HookCtx, Result};
use rust_decimal::Decimal;
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use uuid::Uuid;

fn docstatus(doc: &Doc) -> i64 {
    doc.get("docstatus").and_then(Value::as_i64).unwrap_or(0)
}

/// Sales invoice lines that sell an asset, with their disposal.
fn asset_lines(si: &Doc) -> Vec<(Uuid, Doc)> {
    rows(si, "items").into_iter().filter_map(|r| Some((id(&r, "fa_asset_disposal")?, r))).collect()
}

pub struct DisposalHook;

#[async_trait]
impl DocHook for DisposalHook {
    async fn before_validate(&self, hc: &mut HookCtx<'_>, doc: &mut Doc) -> Result<()> {
        if docstatus(doc) != 0 {
            return Ok(());
        }
        let Some(a) = id(doc, "asset") else { return Ok(()) };
        let current = get(hc.kernel, hc.ctx, hc.tx, "Asset", a).await?;
        set(doc, "company", current.get("company").cloned().unwrap_or(Value::Null));
        if id(doc, "cost_center").is_none() {
            set(doc, "cost_center", current.get("cost_center").cloned().unwrap_or(Value::Null));
        }
        // A preview from what is booked now; the submit books the depreciation due by the date.
        let proceeds = if s(doc, "disposal_type") == Some("Sell") { d(doc, "sale_amount") } else { Decimal::ZERO };
        // Some units of a grouped asset: their share, as the split will make it.
        let (units, all) = (int(doc, "units"), int(&current, "asset_quantity"));
        let co = company(hc.kernel, hc.ctx, hc.tx, id(&current, "company").unwrap_or_default()).await?;
        let share = |v: Decimal| if units >= 1 && units < all { schedule::round(v * Decimal::from(units) / Decimal::from(all), co.precision) } else { v };
        let (cost, accumulated) = (share(d(&current, "total_asset_cost")), share(d(&current, "accumulated_depreciation")));
        let value = cost - accumulated;
        set(doc, "gross_amount", money(cost));
        set(doc, "accumulated_depreciation", money(accumulated));
        set(doc, "net_book_value", money(value));
        set(doc, "proceeds", money(proceeds));
        set(doc, "gain_or_loss", money(proceeds - value));
        Ok(())
    }

    async fn validate(&self, hc: &mut HookCtx<'_>, doc: &Doc) -> Result<()> {
        let a = id(doc, "asset").ok_or_else(|| Error::field("asset", "is required"))?;
        let current = hc.kernel.get_tx(hc.ctx, hc.tx, "Asset", a, false).await?;
        in_service(&current)?;
        if matches!(s(&current, "status"), Some("Out of Order" | "In Maintenance")) {
            return Err(Error::field(
                "asset",
                format!(
                    "asset {} is {}; finish or delete its repair or maintenance first",
                    named(&current),
                    s(&current, "status").unwrap_or_default().to_lowercase()
                ),
            ));
        }
        if doc.get("units").is_some_and(|u| !u.is_null()) && !(1..=int(&current, "asset_quantity")).contains(&int(doc, "units")) {
            return Err(Error::field("units", format!("must be from 1 to {}, the units asset {} has", int(&current, "asset_quantity"), named(&current))));
        }
        let on = day(doc, "disposal_date").ok_or_else(|| Error::field("disposal_date", "is required"))?;
        if on > hc.ctx.today() {
            return Err(Error::field("disposal_date", "cannot be in the future"));
        }
        if day(&current, "available_for_use_date").is_some_and(|f| on < f) {
            return Err(Error::field("disposal_date", "is before the asset was available for use"));
        }
        if s(doc, "disposal_type") == Some("Sell") {
            let co = company(hc.kernel, hc.ctx, hc.tx, id(&current, "company").unwrap_or_default()).await?;
            check_places(doc, "sale_amount", co.precision)?;
        }
        if s(doc, "disposal_type") == Some("Transfer") {
            check_transfer(hc, doc, &current).await?;
        }
        Ok(())
    }

    /// A draft sale keeps its draft invoice in step with it.
    async fn after_save(&self, hc: &mut HookCtx<'_>, doc: &Doc, old: Option<&Doc>) -> Result<()> {
        let (Some(old), Some(si)) = (old, id(doc, "sales_invoice")) else { return Ok(()) };
        if ["sale_amount", "customer", "disposal_date"].iter().all(|f| old.get(*f) == doc.get(*f)) {
            return Ok(());
        }
        let inv = get(hc.kernel, hc.ctx, hc.tx, "SalesInvoice", si).await?;
        if docstatus(&inv) != 0 {
            return Ok(());
        }
        let me = id(doc, "id");
        let items: Vec<Value> = rows(&inv, "items")
            .iter()
            .map(|r| {
                if id(r, "fa_asset_disposal") == me {
                    json!({"id": r.get("id"), "price_list_rate": doc.get("sale_amount")})
                } else {
                    json!({"id": r.get("id")})
                }
            })
            .collect();
        let mut patch = Doc::new();
        patch.insert("items".into(), Value::Array(items));
        patch.insert("customer".into(), doc.get("customer").cloned().unwrap_or(Value::Null));
        patch.insert("posting_date".into(), doc.get("disposal_date").cloned().unwrap_or(Value::Null));
        hc.kernel.update_tx(&elevated(hc.ctx), hc.tx, "SalesInvoice", si, patch, None).await?;
        Ok(())
    }

    async fn before_submit(&self, hc: &mut HookCtx<'_>, doc: &mut Doc) -> Result<()> {
        if s(doc, "disposal_type") != Some("Sell") {
            return Ok(());
        }
        let refuse = || Error::invalid("a sale is completed by its sales invoice: create it from this disposal and submit it");
        let si = id(doc, "sales_invoice").ok_or_else(refuse)?;
        let inv = get(hc.kernel, hc.ctx, hc.tx, "SalesInvoice", si).await?;
        if docstatus(&inv) != 1 {
            return Err(refuse());
        }
        set(doc, "disposal_date", inv.get("posting_date").cloned().unwrap_or(Value::Null));
        Ok(())
    }

    async fn on_submit(&self, hc: &mut HookCtx<'_>, doc: &Doc) -> Result<()> {
        let me = id(doc, "id").ok_or_else(|| Error::internal("disposal without id"))?;
        let mut a = id(doc, "asset").ok_or_else(|| Error::field("asset", "is required"))?;
        let on = day(doc, "disposal_date").ok_or_else(|| Error::field("disposal_date", "is required"))?;
        // Some units of a grouped asset: read again under the asset's lock (another disposal may have
        // taken units since this one was saved), split off, and the part is what this disposes of.
        let units = int(doc, "units");
        if units >= 1 {
            let (grouped, _) = asset::open(hc.kernel, hc.ctx, hc.tx, a).await?;
            let all = int(&grouped, "asset_quantity");
            if units > all {
                return Err(Error::field("units", format!("must be from 1 to {all}, the units asset {} has now", named(&grouped))));
            }
            if units < all {
                let part = asset::split(hc.kernel, hc.ctx, hc.tx, a, units).await?;
                a = id(&part, "id").ok_or_else(|| Error::internal("split without id"))?;
                let mut v = Doc::new();
                v.insert("asset".into(), json!(a.to_string()));
                hc.kernel.set_values_tx(&sys(hc.ctx), hc.tx, "AssetDisposal", me, v).await?;
            }
        }
        let (mut current, old) = asset::open(hc.kernel, hc.ctx, hc.tx, a).await?;
        in_service(&current)?;
        let co = company(hc.kernel, hc.ctx, hc.tx, id(&current, "company").unwrap_or_default()).await?;
        let snapshot = asset::depreciate_to_disposal(hc.kernel, hc.ctx, hc.tx, &mut current, on, me, co.precision).await?;
        let value = asset::net_book_value(hc.tx, hc.ctx, &current, None).await?;
        let accumulated = asset::accumulated(&current, None);
        let cost = value + accumulated;
        let proceeds = match s(doc, "disposal_type") {
            Some("Sell") => {
                let si = id(doc, "sales_invoice").ok_or_else(|| Error::internal("sale without invoice"))?;
                let inv = get(hc.kernel, hc.ctx, hc.tx, "SalesInvoice", si).await?;
                asset_lines(&inv).iter().filter(|(dsp, _)| *dsp == me).map(|(_, r)| d(r, "base_net_amount")).sum()
            }
            _ => Decimal::ZERO,
        };
        // A transfer leaves at its net book value: what the receiving company owes, no gain or loss.
        let transfer = match s(doc, "disposal_type") {
            Some("Transfer") => Some(id(doc, "transfer_account").ok_or_else(|| Error::field("transfer_account", "is required"))?),
            _ => None,
        };
        let gain = if transfer.is_some() { Decimal::ZERO } else { proceeds - value };
        let category = id(&current, "asset_category").ok_or_else(|| Error::internal("asset without category"))?;
        let (_, accounts) = setup::accounts(hc.kernel, hc.ctx, hc.tx, category, co.id).await?;
        let fixed_asset = id(&current, "fixed_asset_account").unwrap_or(accounts.fixed_asset);
        let cc = id(doc, "cost_center").or_else(|| id(&current, "cost_center"));
        let memo = format!("{} of {} {}", s(doc, "disposal_type").unwrap_or("Disposal"), named(&current), s(&current, "asset_name").unwrap_or_default());
        let mut entry = Entry::new(co.id, on, "AssetDisposal", me, s(doc, "number").map(str::to_string));
        entry.memo = Some(memo.clone());
        if !accumulated.is_zero() {
            let acc = match id(&current, "accumulated_depreciation_account") {
                Some(acc) => acc,
                None => accounts.accumulated()?,
            };
            entry.lines.push(Line::new(acc, accumulated, &co.currency_code).cost_center(cc).remarks(memo.clone()));
        }
        // The invoice already credited the proceeds to the fixed asset account.
        entry.lines.push(Line::new(fixed_asset, -(cost - proceeds), &co.currency_code).cost_center(cc).remarks(memo.clone()));
        let mut disposal_account = Value::Null;
        if let Some(acc) = transfer {
            entry.lines.push(Line::new(acc, value, &co.currency_code).cost_center(cc).remarks(memo.clone()));
        } else if !gain.is_zero() {
            let acc = accounts.disposal()?;
            disposal_account = json!(acc.to_string());
            entry.lines.push(Line::new(acc, -gain, &co.currency_code).cost_center(cc).remarks(if gain > Decimal::ZERO {
                "Gain on disposal"
            } else {
                "Loss on disposal"
            }));
        }
        ledger::post(hc, entry, format!("post:{me}:out:common")).await?;
        // A finance book that kept its own depreciation (or value) leaves the difference from the
        // common books on its accounts: its own entry clears it into its gain or loss.
        let mut book_values = Vec::new();
        let mut values_in = HashMap::new();
        for bk in asset::books(&current) {
            let value_in = asset::net_book_value(hc.tx, hc.ctx, &current, Some(bk)).await?;
            let more_depreciation = asset::accumulated(&current, Some(bk)) - accumulated;
            let more_cost = value_in + asset::accumulated(&current, Some(bk)) - cost;
            let more_gain = more_depreciation - more_cost;
            let mut entry = Entry::new(co.id, on, "AssetDisposal", me, s(doc, "number").map(str::to_string));
            entry.memo = Some(format!("{memo}, in a finance book of its own"));
            entry.finance_book = Some(bk);
            if !more_depreciation.is_zero() {
                let acc = match id(&current, "accumulated_depreciation_account") {
                    Some(acc) => acc,
                    None => accounts.accumulated()?,
                };
                entry.lines.push(Line::new(acc, more_depreciation, &co.currency_code).cost_center(cc).remarks(memo.clone()));
            }
            if !more_cost.is_zero() {
                entry.lines.push(Line::new(fixed_asset, -more_cost, &co.currency_code).cost_center(cc).remarks(memo.clone()));
            }
            if !more_gain.is_zero() {
                let other = match transfer {
                    Some(acc) => acc,
                    None => accounts.disposal()?,
                };
                entry.lines.push(Line::new(other, -more_gain, &co.currency_code).cost_center(cc).remarks(memo.clone()));
            }
            if !entry.lines.is_empty() {
                ledger::post(hc, entry, format!("post:{me}:out:{bk}")).await?;
            }
            let book_gain = if transfer.is_some() { Decimal::ZERO } else { proceeds - value_in };
            book_values.push(json!({"finance_book": bk.to_string(), "net_book_value": money(value_in), "gain_or_loss": money(book_gain)}));
            values_in.insert(bk, value_in);
        }
        let mut v = Doc::new();
        if transfer.is_some() {
            let new = transfer_in(hc, doc, &current, &snapshot, (cost, accumulated, value), &values_in, on).await?;
            v.insert("new_asset".into(), json!(new.to_string()));
        }
        let proceeds = if transfer.is_some() { value } else { proceeds };
        v.insert("book_values".into(), if book_values.is_empty() { Value::Null } else { Value::Array(book_values) });
        v.insert("gross_amount".into(), money(cost));
        v.insert("accumulated_depreciation".into(), money(accumulated));
        v.insert("net_book_value".into(), money(value));
        v.insert("proceeds".into(), money(proceeds));
        v.insert("gain_or_loss".into(), money(gain));
        v.insert("disposal_account".into(), disposal_account);
        v.insert("schedule_snapshot".into(), snapshot);
        if s(doc, "disposal_type") == Some("Sell") {
            v.insert("sale_amount".into(), money(proceeds));
        }
        hc.kernel.set_values_tx(&sys(hc.ctx), hc.tx, "AssetDisposal", me, v).await?;
        set(&mut current, "disposal", me.to_string());
        set(&mut current, "disposal_date", on.to_string());
        asset::carry_dates(hc.tx, hc.ctx.tenant, &mut current, false).await?;
        asset::save(hc.kernel, hc.ctx, hc.tx, current, &old, None).await?;
        Ok(())
    }

    async fn before_cancel(&self, hc: &mut HookCtx<'_>, doc: &Doc) -> Result<()> {
        if let Some(si) = id(doc, "sales_invoice").filter(|_| s(doc, "disposal_type") == Some("Sell")) {
            let inv = get(hc.kernel, hc.ctx, hc.tx, "SalesInvoice", si).await?;
            if docstatus(&inv) == 1 {
                return Err(Error::invalid(format!("cancel sales invoice {}; that cancels this disposal", named(&inv))));
            }
        }
        Ok(())
    }

    /// A draft sale's invoice goes first (deleting it frees the disposal).
    async fn before_delete(&self, hc: &mut HookCtx<'_>, doc: &Doc) -> Result<()> {
        if let Some(si) = id(doc, "sales_invoice").filter(|_| docstatus(doc) == 0) {
            let inv = get(hc.kernel, hc.ctx, hc.tx, "SalesInvoice", si).await?;
            if docstatus(&inv) == 0 {
                return Err(Error::invalid(format!("delete draft sales invoice {} first", named(&inv))));
            }
        }
        Ok(())
    }

    async fn on_cancel(&self, hc: &mut HookCtx<'_>, doc: &Doc) -> Result<()> {
        let me = id(doc, "id").ok_or_else(|| Error::internal("disposal without id"))?;
        let a = id(doc, "asset").ok_or_else(|| Error::field("asset", "is required"))?;
        // A transfer is undone whole: the receiving company's asset first, by its own rules.
        if let Some(new) = id(doc, "new_asset") {
            hc.kernel.cancel_tx(&elevated(hc.ctx), hc.tx, "Asset", new, None).await?;
        }
        let (mut current, old) = asset::open(hc.kernel, hc.ctx, hc.tx, a).await?;
        let co = company(hc.kernel, hc.ctx, hc.tx, id(&current, "company").unwrap_or_default()).await?;
        ledger::reverse(hc, co.id, "AssetDisposal", me).await?;
        if let Some(to) = id(doc, "to_company") {
            ledger::reverse(hc, to, "AssetDisposal", me).await?;
        }
        let snapshot = doc.get("schedule_snapshot").cloned().unwrap_or(Value::Null);
        asset::restore_after_disposal(hc.kernel, hc.ctx, hc.tx, &mut current, me, &snapshot).await?;
        set(&mut current, "disposal", Value::Null);
        set(&mut current, "disposal_date", Value::Null);
        asset::carry_dates(hc.tx, hc.ctx.tenant, &mut current, true).await?;
        asset::save(hc.kernel, hc.ctx, hc.tx, current, &old, None).await?;
        Ok(())
    }

    async fn action(&self, hc: &mut HookCtx<'_>, name: &str, doc: &Doc, _params: &Value) -> Result<Option<Value>> {
        if name != "make_sales_invoice" {
            return Ok(None);
        }
        let me = id(doc, "id").ok_or_else(|| Error::internal("disposal without id"))?;
        if let Some(si) = id(doc, "sales_invoice") {
            let inv = get(hc.kernel, hc.ctx, hc.tx, "SalesInvoice", si).await?;
            match docstatus(&inv) {
                0 => return Ok(Some(created("SalesInvoice", &inv))),
                1 => return Err(Error::invalid(format!("sales invoice {} already sells this asset", named(&inv)))),
                _ => {}
            }
        }
        let a = id(doc, "asset").ok_or_else(|| Error::field("asset", "is required"))?;
        let current = get(hc.kernel, hc.ctx, hc.tx, "Asset", a).await?;
        in_service(&current)?;
        let customer = id(doc, "customer").ok_or_else(|| Error::field("customer", "is required"))?;
        if d(doc, "sale_amount") <= Decimal::ZERO {
            return Err(Error::field("sale_amount", "enter the sale amount"));
        }
        let co = company(hc.kernel, hc.ctx, hc.tx, id(&current, "company").unwrap_or_default()).await?;
        let input = json!({
            "company": co.id.to_string(), "customer": customer.to_string(), "posting_date": doc.get("disposal_date"), "currency": co.currency_id.to_string(),
            "cost_center": doc.get("cost_center"), "remarks": format!("Sale of asset {}", named(&current)),
            "items": [{
                "item": current.get("item"), "qty": "1", "price_list_rate": doc.get("sale_amount"), "fa_asset_disposal": me.to_string(),
                "income_account": current.get("fixed_asset_account"), "cost_center": doc.get("cost_center"),
                "description": format!("{} {}", named(&current), s(&current, "asset_name").unwrap_or_default()),
            }],
        });
        let Value::Object(input) = input else { return Err(Error::internal("invoice input")) };
        let inv = create_for_user(hc, "SalesInvoice", input).await?;
        let mut v = Doc::new();
        v.insert("sales_invoice".into(), inv.get("id").cloned().unwrap_or(Value::Null));
        hc.kernel.set_values_tx(&sys(hc.ctx), hc.tx, "AssetDisposal", me, v).await?;
        Ok(Some(created("SalesInvoice", &inv)))
    }
}

/// A transfer's checks: another company of the same currency, each transfer account in its own
/// company, the receiving cost center the receiving company's, the category's accounts there.
async fn check_transfer(hc: &mut HookCtx<'_>, doc: &Doc, current: &Doc) -> Result<()> {
    let from = id(current, "company").unwrap_or_default();
    let to = id(doc, "to_company").ok_or_else(|| Error::field("to_company", "is required"))?;
    if to == from {
        return Err(Error::field("to_company", "is the asset's own company: use an asset movement inside one company"));
    }
    let (a, b) = (company(hc.kernel, hc.ctx, hc.tx, from).await?, company(hc.kernel, hc.ctx, hc.tx, to).await?);
    if a.currency_id != b.currency_id {
        return Err(Error::field("to_company", "the companies keep different currencies: sell the asset instead"));
    }
    let mine = id(doc, "transfer_account").ok_or_else(|| Error::field("transfer_account", "is required"))?;
    setup::check_account(hc.kernel, hc.ctx, hc.tx, mine, from, "transfer_account").await?;
    let theirs = id(doc, "to_transfer_account").ok_or_else(|| Error::field("to_transfer_account", "is required"))?;
    setup::check_account(hc.kernel, hc.ctx, hc.tx, theirs, to, "to_transfer_account").await?;
    if let Some(cc) = id(doc, "to_cost_center") {
        let center = get(hc.kernel, hc.ctx, hc.tx, "CostCenter", cc).await?;
        if id(&center, "company") != Some(to) {
            return Err(Error::field("to_cost_center", "is not a cost center of the receiving company"));
        }
    }
    let category = id(current, "asset_category").ok_or_else(|| Error::internal("asset without category"))?;
    setup::accounts(hc.kernel, hc.ctx, hc.tx, category, to).await?;
    Ok(())
}

/// The receiving half of a transfer: the asset continued in the receiving company, made as the
/// caller (whose right to create an asset there decides), then submitted; and its entry, which
/// takes in the cost and depreciation at the net book value owed (`figures`: cost, accumulated,
/// net book value). Returns the new asset.
async fn transfer_in(
    hc: &mut HookCtx<'_>,
    doc: &Doc,
    current: &Doc,
    snapshot: &Value,
    figures: (Decimal, Decimal, Decimal),
    values_in: &HashMap<Uuid, Decimal>,
    on: chrono::NaiveDate,
) -> Result<Uuid> {
    let (cost, accumulated, value) = figures;
    let me = id(doc, "id").ok_or_else(|| Error::internal("disposal without id"))?;
    let to = id(doc, "to_company").ok_or_else(|| Error::field("to_company", "is required"))?;
    for (bk, value_in) in values_in {
        if *value_in > cost {
            let book = get(hc.kernel, hc.ctx, hc.tx, "FinanceBook", *bk).await?;
            return Err(Error::invalid(format!(
                "in finance book {} asset {} is carried above its cost; it cannot be transferred, sell it",
                s(&book, "finance_book_name").unwrap_or_default(),
                named(current)
            )));
        }
    }
    let a = id(current, "id").ok_or_else(|| Error::internal("asset without id"))?;
    let (mut input, percents) = asset::continued(current, snapshot, me, cost, accumulated, values_in);
    input.insert("company".into(), json!(to.to_string()));
    input.insert("location".into(), doc.get("to_location").cloned().unwrap_or(Value::Null));
    input.insert("cost_center".into(), doc.get("to_cost_center").cloned().unwrap_or(Value::Null));
    let made = hc.kernel.insert_tx(hc.ctx, hc.tx, "Asset", input).await?;
    let new = id(&made, "id").ok_or_else(|| Error::internal("asset without id"))?;
    let mut v = Doc::new();
    v.insert("transferred_from".into(), json!(a.to_string()));
    if !percents["asset"].is_null() {
        v.insert("table_percents".into(), percents["asset"].clone());
    }
    hc.kernel.set_values_tx(&sys(hc.ctx), hc.tx, "Asset", new, v).await?;
    for r in rows(&made, "finance_books") {
        let (Some(row), Some(bk)) = (id(&r, "id"), id(&r, "finance_book")) else { continue };
        let kept = &percents["books"][bk.to_string()];
        if !kept.is_null() {
            let mut w = Doc::new();
            w.insert("table_percents".into(), kept.clone());
            hc.kernel.set_child_values_tx(&sys(hc.ctx), hc.tx, "Asset", "finance_books", row, w).await?;
        }
    }
    let engine = elevated(hc.ctx);
    hc.kernel.submit_tx(&engine, hc.tx, "Asset", new, None).await?;
    let b = get(hc.kernel, hc.ctx, hc.tx, "Asset", new).await?;
    let co = company(hc.kernel, hc.ctx, hc.tx, to).await?;
    let category = id(&b, "asset_category").ok_or_else(|| Error::internal("asset without category"))?;
    let (_, accounts) = setup::accounts(hc.kernel, hc.ctx, hc.tx, category, to).await?;
    let fixed_asset = id(&b, "fixed_asset_account").unwrap_or(accounts.fixed_asset);
    let theirs = id(doc, "to_transfer_account").ok_or_else(|| Error::field("to_transfer_account", "is required"))?;
    let cc = id(&b, "cost_center");
    let memo = format!("Transfer of {} {} from another company", named(&b), s(&b, "asset_name").unwrap_or_default());
    let mut entry = Entry::new(to, on, "AssetDisposal", me, s(doc, "number").map(str::to_string));
    entry.memo = Some(memo.clone());
    entry.lines.push(Line::new(fixed_asset, cost, &co.currency_code).cost_center(cc).remarks(memo.clone()));
    if !accumulated.is_zero() {
        let acc = match id(&b, "accumulated_depreciation_account") {
            Some(acc) => acc,
            None => accounts.accumulated()?,
        };
        entry.lines.push(Line::new(acc, -accumulated, &co.currency_code).cost_center(cc).remarks(memo.clone()));
    }
    entry.lines.push(Line::new(theirs, -value, &co.currency_code).cost_center(cc).remarks(memo.clone()));
    ledger::post(hc, entry, format!("post:{me}:in:common")).await?;
    // A finance book that kept its own value: the mirror of the sending book's entry.
    for (bk, value_in) in values_in {
        let delta = value - *value_in;
        if delta.is_zero() {
            continue;
        }
        let acc = match id(&b, "accumulated_depreciation_account") {
            Some(acc) => acc,
            None => accounts.accumulated()?,
        };
        let mut entry = Entry::new(to, on, "AssetDisposal", me, s(doc, "number").map(str::to_string));
        entry.memo = Some(format!("{memo}, in a finance book of its own"));
        entry.finance_book = Some(*bk);
        entry.lines.push(Line::new(acc, -delta, &co.currency_code).cost_center(cc).remarks(memo.clone()));
        entry.lines.push(Line::new(theirs, delta, &co.currency_code).cost_center(cc).remarks(memo.clone()));
        ledger::post(hc, entry, format!("post:{me}:in:{bk}")).await?;
    }
    Ok(new)
}

pub struct SalesInvoiceHook;

#[async_trait]
impl DocHook for SalesInvoiceHook {
    /// An asset line is always credited to the asset's fixed asset account.
    async fn before_validate(&self, hc: &mut HookCtx<'_>, doc: &mut Doc) -> Result<()> {
        if !installed(hc.ctx) || docstatus(doc) != 0 || asset_lines(doc).is_empty() {
            return Ok(());
        }
        let mut items = rows(doc, "items");
        for r in items.iter_mut() {
            let Some(dsp) = id(r, "fa_asset_disposal") else { continue };
            let disposal = get(hc.kernel, hc.ctx, hc.tx, "AssetDisposal", dsp).await?;
            let current = get(hc.kernel, hc.ctx, hc.tx, "Asset", id(&disposal, "asset").unwrap_or_default()).await?;
            if let Some(acc) = id(&current, "fixed_asset_account") {
                set(r, "income_account", acc.to_string());
            }
        }
        set(doc, "items", Value::Array(items.into_iter().map(Value::Object).collect()));
        Ok(())
    }

    async fn validate(&self, hc: &mut HookCtx<'_>, doc: &Doc) -> Result<()> {
        if !installed(hc.ctx) {
            return Ok(());
        }
        if b(doc, "is_return")
            && let Some(orig) = id(doc, "return_against")
        {
            let inv = get(hc.kernel, hc.ctx, hc.tx, "SalesInvoice", orig).await?;
            if !asset_lines(&inv).is_empty() {
                return Err(Error::field("return_against", "an asset sale is undone by cancelling its invoice, not by a credit note"));
            }
        }
        let lines = asset_lines(doc);
        if lines.is_empty() {
            return Ok(());
        }
        let me = id(doc, "id");
        let mut errors = Vec::new();
        let mut seen = HashSet::new();
        for (i, r) in rows(doc, "items").iter().enumerate() {
            let Some(dsp) = id(r, "fa_asset_disposal") else { continue };
            let err = |f: &str, m: &str| FieldError::new(f, m).in_row("items", i);
            if !seen.insert(dsp) {
                errors.push(err("fa_asset_disposal", "this disposal is on the invoice twice"));
                continue;
            }
            let disposal = get(hc.kernel, hc.ctx, hc.tx, "AssetDisposal", dsp).await?;
            if docstatus(&disposal) == 2 {
                errors.push(err("fa_asset_disposal", "this sale's disposal was cancelled; sell the asset through a new disposal"));
            } else if docstatus(&disposal) != 0 || s(&disposal, "disposal_type") != Some("Sell") {
                errors.push(err("fa_asset_disposal", "must be a draft sale"));
            } else if id(&disposal, "company") != id(doc, "company") || id(&disposal, "customer") != id(doc, "customer") {
                errors.push(err("fa_asset_disposal", "the disposal sells to another customer or company"));
            } else if id(&disposal, "sales_invoice").is_some_and(|x| Some(x) != me) {
                errors.push(err("fa_asset_disposal", "another invoice sells this asset"));
            }
            if d(r, "qty") != Decimal::ONE || d(r, "discount_percent") > Decimal::ZERO {
                errors.push(err("qty", "an asset is sold whole: quantity 1, no line discount"));
            }
        }
        if !errors.is_empty() {
            return Err(Error::Validation(errors));
        }
        if b(doc, "is_return") {
            return Err(Error::field("is_return", "a credit note cannot sell an asset"));
        }
        let cid = id(doc, "company").ok_or_else(|| Error::field("company", "is required"))?;
        let co = company(hc.kernel, hc.ctx, hc.tx, cid).await?;
        if id(doc, "currency").is_some_and(|c| c != co.currency_id) {
            return Err(Error::field("currency", "assets are sold in the company currency"));
        }
        Ok(())
    }

    async fn on_submit(&self, hc: &mut HookCtx<'_>, doc: &Doc) -> Result<()> {
        if !installed(hc.ctx) {
            return Ok(());
        }
        let engine = elevated(hc.ctx);
        for (dsp, _) in asset_lines(doc) {
            let mut v = Doc::new();
            v.insert("sales_invoice".into(), doc.get("id").cloned().unwrap_or(Value::Null));
            v.insert("disposal_date".into(), doc.get("posting_date").cloned().unwrap_or(Value::Null));
            hc.kernel.set_values_tx(&sys(hc.ctx), hc.tx, "AssetDisposal", dsp, v).await?;
            hc.kernel.submit_tx(&engine, hc.tx, "AssetDisposal", dsp, None).await?;
        }
        Ok(())
    }

    async fn on_cancel(&self, hc: &mut HookCtx<'_>, doc: &Doc) -> Result<()> {
        if !installed(hc.ctx) {
            return Ok(());
        }
        let engine = elevated(hc.ctx);
        for (dsp, _) in asset_lines(doc) {
            let disposal = get(hc.kernel, hc.ctx, hc.tx, "AssetDisposal", dsp).await?;
            if docstatus(&disposal) == 1 {
                hc.kernel.cancel_tx(&engine, hc.tx, "AssetDisposal", dsp, None).await?;
            }
        }
        Ok(())
    }

    /// Deleting a draft invoice frees its disposals for a new one.
    async fn before_delete(&self, hc: &mut HookCtx<'_>, doc: &Doc) -> Result<()> {
        if !installed(hc.ctx) {
            return Ok(());
        }
        for (dsp, _) in asset_lines(doc) {
            let disposal = get(hc.kernel, hc.ctx, hc.tx, "AssetDisposal", dsp).await?;
            if id(&disposal, "sales_invoice") == id(doc, "id") && docstatus(&disposal) == 0 {
                let mut v = Doc::new();
                v.insert("sales_invoice".into(), Value::Null);
                hc.kernel.set_values_tx(&sys(hc.ctx), hc.tx, "AssetDisposal", dsp, v).await?;
            }
        }
        Ok(())
    }
}

/// Depreciation entries belong to their asset's schedule: they are reversed by cancelling the
/// asset or its disposal (or corrected by a value adjustment), never one by one.
pub struct JournalEntryGuard;

#[async_trait]
impl DocHook for JournalEntryGuard {
    async fn before_cancel(&self, hc: &mut HookCtx<'_>, doc: &Doc) -> Result<()> {
        if !installed(hc.ctx) {
            return Ok(());
        }
        let Some(je) = id(doc, "id") else { return Ok(()) };
        let asset: Option<String> = sqlx::query_scalar(
            "select coalesce(a.number, a.id::text) from e_asset a where a.tenant_id = $1 and ( \
               exists (select 1 from e_asset__schedule r where r.tenant_id = a.tenant_id and r.parent_id = a.id \
                 and (r.journal_entry = $2 or r.book_entries @> jsonb_build_array(jsonb_build_object('journal_entry', $2::text)))) \
               or exists (select 1 from e_asset__book_schedule r where r.tenant_id = a.tenant_id and r.parent_id = a.id and r.journal_entry = $2)) limit 1",
        )
        .bind(hc.ctx.tenant)
        .bind(je)
        .fetch_optional(&mut **hc.tx)
        .await?;
        if let Some(n) = asset {
            return Err(Error::invalid(format!(
                "this entry books depreciation of asset {n}; it is reversed by cancelling the asset or its disposal (use a value adjustment to correct the asset's value)"
            )));
        }
        Ok(())
    }
}
