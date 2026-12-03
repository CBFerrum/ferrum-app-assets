//! Assets's postings, through ERP's ledger operations (`accounting.company.post_entry` and `reverse_entries`, package
//! `accounting` 0.4.4): the only place that names them. Each call runs in the caller's transaction with Assets's own
//! key, so a retried request answers the first receipt and posts nothing more; nothing is read from ERP's tables.

use chrono::NaiveDate;
use ferrum_kernel::capability::Invocation;
use ferrum_kernel::{Error, HookCtx, Result};
use rust_decimal::Decimal;
use serde_json::{Map, Value, json};
use uuid::Uuid;

pub(crate) const POST: &str = "accounting.company.post_entry";
pub(crate) const REVERSE: &str = "accounting.company.reverse_entries";

/// One line of an entry: an account, a signed amount in the company's currency (above zero a debit), a cost center
/// and remarks: all Assets posts.
pub(crate) struct Line {
    account: Uuid,
    amount: Decimal,
    cost_center: Option<Uuid>,
    remarks: Option<String>,
}

impl Line {
    /// The same three arguments as ERP's, so the call sites keep their text: the currency is always the company's.
    pub(crate) fn new(account: Uuid, amount: Decimal, _currency: &str) -> Line {
        Line { account, amount, cost_center: None, remarks: None }
    }

    pub(crate) fn cost_center(mut self, c: Option<Uuid>) -> Line {
        self.cost_center = c;
        self
    }

    pub(crate) fn remarks(mut self, r: impl Into<String>) -> Line {
        self.remarks = Some(r.into());
        self
    }
}

/// One entry for one of Assets's records, in one company (and, with `finance_book`, adjusting that book alone).
pub(crate) struct Entry {
    pub company: Uuid,
    pub posting_date: NaiveDate,
    pub source_entity: String,
    pub source_id: Uuid,
    pub source_number: Option<String>,
    pub memo: Option<String>,
    pub finance_book: Option<Uuid>,
    pub lines: Vec<Line>,
}

impl Entry {
    pub(crate) fn new(company: Uuid, posting_date: NaiveDate, source_entity: &str, source_id: Uuid, source_number: Option<String>) -> Entry {
        Entry { company, posting_date, source_entity: source_entity.to_string(), source_id, source_number, memo: None, finance_book: None, lines: Vec::new() }
    }
}

/// The rows `post_entry` takes for `lines`: a debit above zero, a credit below, never both; zero lines left out.
fn rows(lines: &[Line]) -> Vec<Value> {
    lines
        .iter()
        .filter(|l| !l.amount.is_zero())
        .map(|l| {
            let mut row = Map::new();
            row.insert("account".into(), json!(l.account.to_string()));
            if l.amount > Decimal::ZERO {
                row.insert("debit".into(), json!(l.amount.to_string()));
            } else {
                row.insert("credit".into(), json!((-l.amount).to_string()));
            }
            if let Some(c) = l.cost_center {
                row.insert("cost_center".into(), json!(c.to_string()));
            }
            if let Some(r) = &l.remarks {
                row.insert("remarks".into(), json!(r));
            }
            Value::Object(row)
        })
        .collect()
}

/// The parameters of `post_entry` for `entry`: none when every line is zero (nothing to post). ERP merges and rounds
/// (`merge: true`), as the crate's `ledger::post` did.
fn post_params(entry: &Entry) -> Result<Option<Value>> {
    let rows = rows(&entry.lines);
    if rows.is_empty() {
        return Ok(None);
    }
    let mut p = Map::new();
    p.insert("posting_date".into(), json!(entry.posting_date.to_string()));
    p.insert("source_entity".into(), json!(entry.source_entity));
    p.insert("source_id".into(), json!(entry.source_id.to_string()));
    if let Some(n) = &entry.source_number {
        p.insert("source_number".into(), json!(n));
    }
    if let Some(m) = &entry.memo {
        p.insert("memo".into(), json!(m));
    }
    if let Some(b) = entry.finance_book {
        p.insert("finance_book".into(), json!(b.to_string()));
    }
    p.insert("merge".into(), json!(true));
    // `lines` is a text parameter: the JSON list as a string.
    p.insert("lines".into(), json!(serde_json::to_string(&rows).map_err(|e| Error::internal(e.to_string()))?));
    Ok(Some(Value::Object(p)))
}

/// Posts `entry` through ERP's `post_entry`, once for `key` (the gate stores it as `assets:<key>`).
pub(crate) async fn post(hc: &mut HookCtx<'_>, entry: Entry, key: String) -> Result<()> {
    let Some(params) = post_params(&entry)? else { return Ok(()) };
    let inv = Invocation::new(POST, json!({"id": entry.company.to_string(), "params": params})).key(key);
    hc.kernel.call_tx(&crate::keys::handle(hc.kernel)?, hc.ctx, hc.tx, &inv).await.map(|_| ()).map_err(|e| absent(e, POST))
}

/// Reverses, through ERP's `reverse_entries`, every entry posted for the record in `company` and not yet reversed,
/// each dated like its original (today where that period is closed). Once per record and company.
pub(crate) async fn reverse(hc: &mut HookCtx<'_>, company: Uuid, source_entity: &str, source_id: Uuid) -> Result<()> {
    let params = json!({"source_entity": source_entity, "source_id": source_id.to_string(), "as_original": true});
    let inv = Invocation::new(REVERSE, json!({"id": company.to_string(), "params": params})).key(format!("reverse:{source_id}:{company}"));
    hc.kernel.call_tx(&crate::keys::handle(hc.kernel)?, hc.ctx, hc.tx, &inv).await.map(|_| ()).map_err(|e| absent(e, REVERSE))
}

/// ERP without the operation says so in words a person can act on; any other refusal (a closed period, an account of
/// another company) reaches the person as ERP words it.
fn absent(e: Error, capability: &str) -> Error {
    if e.code() == "capability_unavailable" {
        Error::invalid(format!("Assets posts through ERP's {capability} (accounting 0.4.4 or later), which is not installed here: update ERP. {e}"))
    } else {
        e
    }
}
