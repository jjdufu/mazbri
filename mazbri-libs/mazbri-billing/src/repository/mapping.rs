use crate::service::AccountBalance;
use rust_decimal::Decimal;
use sqlx::Row;
#[derive(Debug, Clone)]
pub struct AccountBalanceRow {
    pub balance: Decimal,
    pub credit_limit: Decimal,
    pub available_balance: Decimal,
    pub billing_cycle: Option<String>,
}
impl From<AccountBalanceRow> for AccountBalance {
    fn from(row: AccountBalanceRow) -> Self {
        Self {
            balance: row.balance,
            credit_limit: row.credit_limit,
            available: row.available_balance,
            billing_cycle: row.billing_cycle,
        }
    }
}
pub fn map_account_balance_row(r: &sqlx::postgres::PgRow) -> AccountBalanceRow {
    AccountBalanceRow {
        balance: r.get("balance"),
        credit_limit: r.get("credit_limit"),
        available_balance: r.get("available_balance"),
        billing_cycle: r.get("billing_cycle"),
    }
}
