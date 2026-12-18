use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct BillingCode(pub u16);

impl BillingCode {
    pub const SUCCESS: Self = Self(0);
    pub const BAD_REQUEST: Self = Self(1000);
    pub const NOT_FOUND: Self = Self(1400);
    pub const RATE_LIMIT_EXCEEDED: Self = Self(1500);
    pub const UPSTREAM_TIMEOUT: Self = Self(2201);
    pub const UPSTREAM_ERROR: Self = Self(2400);

    #[must_use]
    pub const fn default_billable(self) -> bool {
        let code = self.0;
        if code < 1000 {
            let sub_category = (code / 100) % 10;
            return !matches!(sub_category, 1..=5);
        }
        false
    }
}

impl Default for BillingCode {
    fn default() -> Self {
        Self::SUCCESS
    }
}

impl std::fmt::Display for BillingCode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:04}", self.0)
    }
}

impl From<u16> for BillingCode {
    fn from(value: u16) -> Self {
        Self(value)
    }
}

impl From<BillingCode> for u16 {
    fn from(code: BillingCode) -> Self {
        code.0
    }
}
