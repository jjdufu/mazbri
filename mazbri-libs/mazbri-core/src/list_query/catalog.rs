use super::types::FilterOp;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FilterValueType {
    String,
    Enum,
    Bool,
    Int,
    Uint,
    Decimal,
    Datetime,
    Uuid,
}

#[derive(Debug, Clone)]
pub struct FilterFieldDef {
    pub field: &'static str,
    pub value_type: FilterValueType,
    pub ops: &'static [FilterOp],
    pub in_q: bool,
    pub requires_time_window: bool,
    /// Backend SQL/CH expression (identifier or safe expression).
    pub sql_expr: &'static str,
}

#[derive(Debug, Clone)]
pub struct ResourceFilterCatalog {
    pub resource: &'static str,
    pub fields: &'static [FilterFieldDef],
    pub max_filters: usize,
}

impl ResourceFilterCatalog {
    #[must_use]
    pub fn field(&self, name: &str) -> Option<&FilterFieldDef> {
        self.fields.iter().find(|f| f.field == name)
    }

    pub fn q_fields(&self) -> impl Iterator<Item = &FilterFieldDef> {
        self.fields.iter().filter(|f| f.in_q)
    }

    #[must_use]
    pub fn field_names(&self) -> Vec<&'static str> {
        self.fields.iter().map(|f| f.field).collect()
    }
}
