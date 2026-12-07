use proj2::DataType;
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ColumnType {
    #[serde(rename = "INT64")]
    Int64,
    #[serde(rename = "VARCHAR")]
    Varchar,
}

impl ColumnType {
    pub fn parse(name: &str) -> Option<Self> {
        match name {
            "INT64" => Some(Self::Int64),
            "VARCHAR" => Some(Self::Varchar),
            _ => None,
        }
    }

    pub fn data_type(self) -> DataType {
        match self {
            Self::Int64 => DataType::Int64,
            Self::Varchar => DataType::Varchar,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ColumnDef {
    pub name: String,
    #[serde(rename = "type")]
    pub column_type: ColumnType,
}

impl ColumnDef {
    pub fn field(&self) -> proj2::Field {
        proj2::Field {
            name: self.name.clone(),
            data_type: self.column_type.data_type(),
        }
    }
}

/// Kept in the submitted form, so `GET /query` returns it unchanged.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(untagged, rename_all_fields = "camelCase")]
pub enum SelectQuery {
    /// Interface v1, selects all columns.
    WholeTable { table_name: String },
    /// Only column references and LIMIT are supported for now.
    Columns {
        column_clauses: Vec<ColumnReference>,
        #[serde(skip_serializing_if = "Option::is_none")]
        limit_clause: Option<LimitClause>,
    },
}

/// Without `columnName` it means all columns of the table.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ColumnReference {
    pub table_name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub column_name: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct LimitClause {
    pub limit: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CopyQuery {
    pub source_filepath: String,
    pub destination_table_name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub destination_columns: Option<Vec<String>>,
    pub does_csv_contain_header: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(untagged)]
pub enum QueryDefinition {
    Select(SelectQuery),
    Copy(CopyQuery),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "UPPERCASE")]
pub enum QueryStatus {
    Created,
    Planning,
    Running,
    Completed,
    Failed,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Problem {
    pub error: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub context: Option<String>,
}

impl Problem {
    pub fn new(error: impl Into<String>) -> Self {
        Self {
            error: error.into(),
            context: None,
        }
    }

    pub fn with_context(error: impl Into<String>, context: impl Into<String>) -> Self {
        Self {
            error: error.into(),
            context: Some(context.into()),
        }
    }
}
