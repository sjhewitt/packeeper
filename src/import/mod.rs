//! Bank file import: parse, find duplicates, match manual entries, apply rules.

pub mod csv;
pub mod ofx;

use std::collections::HashSet;

use chrono::{Days, NaiveDate};
use sqlx::SqlitePool;

use crate::db;
use crate::models::{Account, LineItem, Rule};

/// One row from a bank file, before it becomes a transaction.
#[derive(Debug, Clone)]
pub struct BankRow {
    pub date: NaiveDate,
    pub description: String,
    pub amount_cents: i64,
    pub balance_cents: Option<i64>,
    pub reference: String,
    pub bank_ref: String,
}

impl BankRow {
    pub fn amount(&self) -> crate::money::Money {
        crate::money::Money(self.amount_cents)
    }

    pub fn balance(&self) -> Option<crate::money::Money> {
        self.balance_cents.map(crate::money::Money)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RowStatus {
    New,
    Duplicate,
    /// Matches a manual entry (such as a cheque) that is waiting for the bank.
    MatchesManual(i64),
    /// Has the same amount as a cleared transaction in the books, a few days
    /// apart, but a different bank key. Some banks change a transaction's ID or
    /// text between downloads. The import skips the row unless the treasurer
    /// ticks "Import anyway".
    PossibleDuplicate(i64),
    /// Dated before the account's opening balance, so already counted in it.
    BeforeOpening,
}

impl RowStatus {
    pub fn label(self) -> &'static str {
        match self {
            RowStatus::New => "new",
            RowStatus::Duplicate => "already imported",
            RowStatus::MatchesManual(_) => "matches manual entry",
            RowStatus::PossibleDuplicate(_) => "possible duplicate",
            RowStatus::BeforeOpening => "before opening date",
        }
    }

    pub fn css(self) -> &'static str {
        match self {
            RowStatus::New => "new",
            RowStatus::Duplicate => "dup",
            RowStatus::MatchesManual(_) => "match",
            RowStatus::PossibleDuplicate(_) => "possible",
            RowStatus::BeforeOpening => "dup",
        }
    }
}

/// Manual entries are matched to bank rows within this many days.
const MATCH_WINDOW_DAYS: i64 = 30;

/// A possible duplicate is at most this many days from the transaction in the
/// books. A pending transaction can get a later date when it posts.
pub const POSSIBLE_DUPLICATE_DAYS: u64 = 5;

/// Works out what each row would do, without writing anything.
pub async fn classify(pool: &SqlitePool, account: &Account, rows: &[BankRow]) -> anyhow::Result<Vec<RowStatus>> {
    let account_id = account.id;
    let mut claimed: Vec<i64> = Vec::new();
    // Transactions in the books that a row of this file has the key of.
    let mut known: HashSet<i64> = HashSet::new();
    let mut out = Vec::with_capacity(rows.len());
    for row in rows {
        if row.date < account.opening_date {
            out.push(RowStatus::BeforeOpening);
            continue;
        }
        if let Some(id) = known_as(pool, account_id, &row.bank_ref).await? {
            known.insert(id);
            out.push(RowStatus::Duplicate);
            continue;
        }
        match find_manual_match(pool, account_id, row, &claimed).await? {
            Some(id) => {
                claimed.push(id);
                out.push(RowStatus::MatchesManual(id));
            }
            None => out.push(RowStatus::New),
        }
    }
    mark_possible_duplicates(pool, account, rows, &known, &mut out).await?;
    Ok(out)
}

/// The transaction in this account that has this bank key, as its own key or
/// as a key from a skipped possible duplicate.
async fn known_as(pool: &SqlitePool, account_id: i64, bank_ref: &str) -> anyhow::Result<Option<i64>> {
    Ok(sqlx::query_scalar(
        "SELECT id FROM transactions WHERE account_id = ? AND bank_ref = ?
         UNION ALL
         SELECT t.id FROM bank_ref_aliases a JOIN transactions t ON t.id = a.transaction_id
         WHERE t.account_id = ? AND a.bank_ref = ?
         LIMIT 1",
    )
    .bind(account_id)
    .bind(bank_ref)
    .bind(account_id)
    .bind(bank_ref)
    .fetch_optional(pool)
    .await?)
}

/// Marks a new row as a possible duplicate of a cleared transaction with the
/// same amount, at most `POSSIBLE_DUPLICATE_DAYS` apart. A transaction that a
/// row of this file has the key of is not a candidate: the file already shows
/// it. Different cheque numbers are different transactions. Each transaction
/// pairs with one row: the same text first, then the nearest date.
async fn mark_possible_duplicates(
    pool: &SqlitePool,
    account: &Account,
    rows: &[BankRow],
    known: &HashSet<i64>,
    statuses: &mut [RowStatus],
) -> anyhow::Result<()> {
    let window = Days::new(POSSIBLE_DUPLICATE_DAYS);
    // (other text, days apart, row, transaction), so that sorting puts the best pairs first.
    let mut pairs: Vec<(bool, i64, usize, i64)> = Vec::new();
    for (i, row) in rows.iter().enumerate() {
        if statuses[i] != RowStatus::New {
            continue;
        }
        let candidates: Vec<(i64, NaiveDate, String, String)> = sqlx::query_as(
            "SELECT id, date, description, reference FROM transactions
             WHERE account_id = ? AND cleared = 1 AND amount_cents = ? AND date >= ? AND date <= ?",
        )
        .bind(account.id)
        .bind(row.amount_cents)
        .bind((row.date - window).max(account.opening_date))
        .bind(row.date + window)
        .fetch_all(pool)
        .await?;
        for (id, date, description, reference) in candidates {
            let other_cheque = !reference.is_empty() && !row.reference.is_empty() && reference != row.reference;
            if known.contains(&id) || other_cheque {
                continue;
            }
            pairs.push((!same_text(&description, &row.description), (row.date - date).num_days().abs(), i, id));
        }
    }
    pairs.sort();
    let mut paired: HashSet<i64> = HashSet::new();
    for (_, _, i, id) in pairs {
        if statuses[i] == RowStatus::New && !paired.contains(&id) {
            paired.insert(id);
            statuses[i] = RowStatus::PossibleDuplicate(id);
        }
    }
    Ok(())
}

fn same_text(a: &str, b: &str) -> bool {
    let words = |s: &str| s.split_whitespace().map(str::to_lowercase).collect::<Vec<_>>();
    words(a) == words(b)
}

/// An uncleared manual entry with the same amount, close in date. A matching
/// cheque number wins over date distance.
async fn find_manual_match(
    pool: &SqlitePool,
    account_id: i64,
    row: &BankRow,
    claimed: &[i64],
) -> anyhow::Result<Option<i64>> {
    let candidates: Vec<(i64, NaiveDate, String)> = sqlx::query_as(
        "SELECT id, date, reference FROM transactions
         WHERE account_id = ? AND cleared = 0 AND amount_cents = ?",
    )
    .bind(account_id)
    .bind(row.amount_cents)
    .fetch_all(pool)
    .await?;
    let best = candidates
        .into_iter()
        .filter(|(id, _, _)| !claimed.contains(id))
        .filter(|(_, date, _)| (row.date - *date).num_days().abs() <= MATCH_WINDOW_DAYS)
        .filter(|(_, _, reference)| reference.is_empty() || row.reference.is_empty() || *reference == row.reference)
        .min_by_key(|(_, date, reference)| {
            let cheque_match = !reference.is_empty() && *reference == row.reference;
            (!cheque_match, (row.date - *date).num_days().abs())
        });
    Ok(best.map(|(id, _, _)| id))
}

#[derive(Debug, Default, Clone)]
pub struct ImportResult {
    pub total: i64,
    pub new: i64,
    pub duplicate: i64,
    pub matched: i64,
    /// Possible duplicates that the import skipped.
    pub possible: i64,
    pub before_opening: i64,
    pub auto_assigned: i64,
}

/// Writes the rows. Runs in one database transaction. `statement_balance` is
/// the bank's closing balance from an OFX file; it is recorded on the last
/// transaction on or before its date, so that reports can check the books against the bank.
/// `import_anyway` holds the positions of possible duplicates to add as new
/// transactions. The import skips the other possible duplicates and keeps
/// their keys, so that the next import knows them.
pub async fn apply(
    pool: &SqlitePool,
    account: &Account,
    batch_id: i64,
    rows: &[BankRow],
    statement_balance: Option<(NaiveDate, i64)>,
    import_anyway: &[usize],
) -> anyhow::Result<ImportResult> {
    let statuses = classify(pool, account, rows).await?;
    let rules = rules_for(pool, account).await?;
    let now = db::now();
    let mut result = ImportResult { total: rows.len() as i64, ..Default::default() };
    let mut tx = pool.begin().await?;
    for (i, (row, status)) in rows.iter().zip(statuses).enumerate() {
        let status = match status {
            RowStatus::PossibleDuplicate(_) if import_anyway.contains(&i) => RowStatus::New,
            other => other,
        };
        match status {
            RowStatus::Duplicate => result.duplicate += 1,
            RowStatus::BeforeOpening => result.before_opening += 1,
            RowStatus::PossibleDuplicate(id) => {
                result.possible += 1;
                sqlx::query(
                    "INSERT OR IGNORE INTO bank_ref_aliases (transaction_id, bank_ref, import_batch_id)
                     VALUES (?, ?, ?)",
                )
                .bind(id)
                .bind(&row.bank_ref)
                .bind(batch_id)
                .execute(&mut *tx)
                .await?;
            }
            RowStatus::MatchesManual(id) => {
                result.matched += 1;
                sqlx::query(
                    "UPDATE transactions
                     SET date = ?, description = ?, bank_balance_cents = ?, bank_ref = ?,
                         import_batch_id = ?, cleared = 1,
                         reference = CASE WHEN reference = '' THEN ? ELSE reference END
                     WHERE id = ?",
                )
                .bind(row.date)
                .bind(&row.description)
                .bind(row.balance_cents)
                .bind(&row.bank_ref)
                .bind(batch_id)
                .bind(&row.reference)
                .bind(id)
                .execute(&mut *tx)
                .await?;
            }
            RowStatus::New => {
                result.new += 1;
                let rule = match_rule(&rules, &row.description);
                let id = sqlx::query(
                    "INSERT INTO transactions
                       (account_id, date, description, payee, amount_cents, reference,
                        bank_balance_cents, source, import_batch_id, bank_ref, cleared, created_at)
                     VALUES (?, ?, ?, ?, ?, ?, ?, 'import', ?, ?, 1, ?)",
                )
                .bind(account.id)
                .bind(row.date)
                .bind(&row.description)
                .bind(rule.map(|(r, _)| r.payee.as_str()).unwrap_or(""))
                .bind(row.amount_cents)
                .bind(&row.reference)
                .bind(row.balance_cents)
                .bind(batch_id)
                .bind(&row.bank_ref)
                .bind(&now)
                .execute(&mut *tx)
                .await?
                .last_insert_rowid();
                if let Some((rule, line_item)) = rule {
                    result.auto_assigned += 1;
                    sqlx::query(
                        "INSERT INTO allocations (transaction_id, line_item_id, amount_cents, fundraiser_id)
                         VALUES (?, ?, ?, ?)",
                    )
                    .bind(id)
                    .bind(line_item.id)
                    .bind(row.amount_cents)
                    // rules_for keeps only rules in the account's fund; fundraisers are general only.
                    // A rule's own fundraiser comes first, then the line item's.
                    .bind(if account.is_gaming() { None } else { rule.fundraiser_id.or(line_item.fundraiser_id) })
                    .execute(&mut *tx)
                    .await?;
                }
            }
        }
    }
    sqlx::query(
        "UPDATE import_batches
         SET status = 'done', rows_total = ?, rows_new = ?, rows_duplicate = ?, rows_matched = ?,
             rows_possible = ?
         WHERE id = ?",
    )
    .bind(result.total)
    .bind(result.new)
    .bind(result.duplicate)
    .bind(result.matched)
    .bind(result.possible)
    .bind(batch_id)
    .execute(&mut *tx)
    .await?;
    if let Some((date, balance)) = statement_balance {
        sqlx::query(
            "UPDATE transactions SET bank_balance_cents = ?
             WHERE id = (SELECT id FROM transactions WHERE account_id = ? AND cleared = 1 AND date <= ?
                         ORDER BY date DESC, id DESC LIMIT 1)",
        )
        .bind(balance)
        .bind(account.id)
        .bind(date)
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    Ok(result)
}

/// Rules that can apply to this account, longest pattern first. A rule only
/// applies if its line item is in the same fund as the account.
pub async fn rules_for(pool: &SqlitePool, account: &Account) -> anyhow::Result<Vec<(Rule, LineItem)>> {
    let rules: Vec<Rule> = sqlx::query_as("SELECT * FROM rules WHERE account_id IS NULL OR account_id = ?")
        .bind(account.id)
        .fetch_all(pool)
        .await?;
    let items = db::line_items(pool).await?;
    let mut out: Vec<(Rule, LineItem)> = rules
        .into_iter()
        .filter_map(|r| {
            let li = items.iter().find(|li| li.id == r.line_item_id)?.clone();
            (li.fund() == account.fund() && li.active).then_some((r, li))
        })
        .collect();
    out.sort_by_key(|(r, _)| std::cmp::Reverse(r.pattern.len()));
    Ok(out)
}

pub fn match_rule<'a>(rules: &'a [(Rule, LineItem)], description: &str) -> Option<(&'a Rule, &'a LineItem)> {
    let d = description.to_lowercase();
    rules
        .iter()
        .find(|(r, _)| !r.pattern.trim().is_empty() && d.contains(&r.pattern.trim().to_lowercase()))
        .map(|(r, li)| (r, li))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn d(s: &str) -> NaiveDate {
        NaiveDate::parse_from_str(s, "%Y-%m-%d").unwrap()
    }

    fn row(date: &str, cents: i64, text: &str, key: &str) -> BankRow {
        BankRow {
            date: d(date),
            description: text.into(),
            amount_cents: cents,
            balance_cents: None,
            reference: String::new(),
            bank_ref: key.into(),
        }
    }

    /// An empty PAC with one general account that opens on 2026-09-01.
    async fn books(name: &str) -> (SqlitePool, Account, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!("pac-import-{name}-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let pool = crate::server::open_single(&dir).await.unwrap();
        let id = sqlx::query(
            "INSERT INTO accounts (name, kind, opening_date, opening_balance_cents)
             VALUES ('General', 'general', '2026-09-01', 0)",
        )
        .execute(&pool)
        .await
        .unwrap()
        .last_insert_rowid();
        let account = db::account(&pool, id).await.unwrap().unwrap();
        (pool, account, dir)
    }

    async fn batch(pool: &SqlitePool, account: &Account) -> i64 {
        sqlx::query(
            "INSERT INTO import_batches (account_id, filename, stored_name, format, created_at)
             VALUES (?, 'bank.ofx', 'bank.ofx', 'ofx', '2026-10-20')",
        )
        .bind(account.id)
        .execute(pool)
        .await
        .unwrap()
        .last_insert_rowid()
    }

    async fn id_of(pool: &SqlitePool, key: &str) -> i64 {
        sqlx::query_scalar("SELECT id FROM transactions WHERE bank_ref = ?").bind(key).fetch_one(pool).await.unwrap()
    }

    /// The bank gives a transaction a new key and a later date. The import
    /// skips it, and the next import knows the new key.
    #[tokio::test]
    async fn a_new_key_for_a_known_transaction_is_skipped_and_remembered() {
        let (pool, account, dir) = books("new-key").await;
        let first = [row("2026-10-13", -15230, "COSTCO", "ofx:P1"), row("2026-10-14", 2000, "E-TRANSFER", "ofx:P2")];
        let b1 = batch(&pool, &account).await;
        apply(&pool, &account, b1, &first, None, &[]).await.unwrap();
        let costco = id_of(&pool, "ofx:P1").await;

        let second = [
            row("2026-10-15", -15230, "COSTCO WHOLESALE", "ofx:Q1"),
            row("2026-10-14", 2000, "E-TRANSFER", "ofx:P2"),
            // Another $20 two days later. The file shows the first $20 by its key, so this one is new.
            row("2026-10-16", 2000, "E-TRANSFER", "ofx:Q3"),
        ];
        let statuses = classify(&pool, &account, &second).await.unwrap();
        assert_eq!(statuses, [RowStatus::PossibleDuplicate(costco), RowStatus::Duplicate, RowStatus::New]);
        let b2 = batch(&pool, &account).await;
        let r = apply(&pool, &account, b2, &second, None, &[]).await.unwrap();
        assert_eq!((r.new, r.duplicate, r.possible), (1, 1, 1));
        let costcos: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM transactions WHERE amount_cents = -15230")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(costcos, 1);
        let rows_possible: i64 = sqlx::query_scalar("SELECT rows_possible FROM import_batches WHERE id = ?")
            .bind(b2)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(rows_possible, 1);

        // The next download has the new key again: an exact duplicate now.
        let third = [row("2026-10-15", -15230, "COSTCO WHOLESALE", "ofx:Q1")];
        assert_eq!(classify(&pool, &account, &third).await.unwrap(), [RowStatus::Duplicate]);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn import_anyway_adds_a_possible_duplicate() {
        let (pool, account, dir) = books("anyway").await;
        let b1 = batch(&pool, &account).await;
        apply(&pool, &account, b1, &[row("2026-10-13", 2000, "E-TRANSFER", "csv:a")], None, &[]).await.unwrap();
        let second = [row("2026-10-15", 2000, "E-TRANSFER", "csv:b")];
        assert!(matches!(classify(&pool, &account, &second).await.unwrap()[0], RowStatus::PossibleDuplicate(_)));
        let b2 = batch(&pool, &account).await;
        let r = apply(&pool, &account, b2, &second, None, &[0]).await.unwrap();
        assert_eq!((r.new, r.possible), (1, 0));
        let aliases: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM bank_ref_aliases").fetch_one(&pool).await.unwrap();
        assert_eq!(aliases, 0);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Pairs go by text, then by date, not by the order of the rows in the file.
    #[tokio::test]
    async fn the_closest_row_is_the_possible_duplicate() {
        let (pool, account, dir) = books("closest").await;
        let b1 = batch(&pool, &account).await;
        apply(&pool, &account, b1, &[row("2026-10-13", 2000, "E-TRANSFER A PARENT", "ofx:1")], None, &[])
            .await
            .unwrap();
        let known = id_of(&pool, "ofx:1").await;
        let second = [
            row("2026-10-15", 2000, "E-TRANSFER ANOTHER PARENT", "ofx:X2"),
            row("2026-10-13", 2000, "e-transfer  a parent", "ofx:X1"),
        ];
        let statuses = classify(&pool, &account, &second).await.unwrap();
        assert_eq!(statuses, [RowStatus::New, RowStatus::PossibleDuplicate(known)]);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Different cheque numbers are different cheques. A transaction more than
    /// `POSSIBLE_DUPLICATE_DAYS` away is not a candidate.
    #[tokio::test]
    async fn what_is_not_a_possible_duplicate() {
        let (pool, account, dir) = books("not").await;
        let b1 = batch(&pool, &account).await;
        let mut cheque = row("2026-10-05", -8000, "CHEQUE", "ofx:C104");
        cheque.reference = "104".into();
        apply(&pool, &account, b1, &[cheque.clone(), row("2026-10-01", 4000, "DEPOSIT", "ofx:D1")], None, &[])
            .await
            .unwrap();
        let mut other = row("2026-10-07", -8000, "CHEQUE", "ofx:C105");
        other.reference = "105".into();
        let later = row("2026-10-07", 4000, "DEPOSIT", "ofx:D2");
        let statuses = classify(&pool, &account, &[other, later]).await.unwrap();
        assert_eq!(statuses, [RowStatus::New, RowStatus::New]);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A transaction typed in by hand and marked cleared is a candidate too.
    #[tokio::test]
    async fn a_cleared_manual_entry_is_a_candidate() {
        let (pool, account, dir) = books("manual").await;
        let manual = sqlx::query(
            "INSERT INTO transactions (account_id, date, description, amount_cents, source, cleared, created_at)
             VALUES (?, '2026-10-10', 'Bake sale cash', 31500, 'manual', 1, '2026-10-10')",
        )
        .bind(account.id)
        .execute(&pool)
        .await
        .unwrap()
        .last_insert_rowid();
        let rows = [row("2026-10-11", 31500, "BRANCH DEPOSIT", "csv:z")];
        assert_eq!(classify(&pool, &account, &rows).await.unwrap(), [RowStatus::PossibleDuplicate(manual)]);
        let _ = std::fs::remove_dir_all(dir);
    }
}
