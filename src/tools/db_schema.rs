use super::traits::{Tool, ToolResult};
use crate::config::DbConnectionConfig;
use crate::db::build_adapter;
use async_trait::async_trait;
use serde_json::json;

/// Retrieve the schema (tables/collections and their columns) for a configured database.
pub struct DbSchemaTool {
    connections: Vec<DbConnectionConfig>,
}

impl DbSchemaTool {
    pub fn new(connections: Vec<DbConnectionConfig>) -> Self {
        Self { connections }
    }
}

#[async_trait]
impl Tool for DbSchemaTool {
    fn name(&self) -> &str {
        "db_schema"
    }

    fn description(&self) -> &str {
        "Retrieve the schema of a configured database connection. \
         Returns tables/collections with their columns and types. \
         Run this before db_query to understand the available data structure."
    }

    fn parameters_schema(&self) -> serde_json::Value {
        let names: Vec<String> = self.connections.iter().map(|c| c.name.clone()).collect();
        let descs: Vec<String> = self
            .connections
            .iter()
            .map(|c| {
                format!(
                    "{} ({:?}{})",
                    c.name,
                    c.driver,
                    c.database.as_deref().map(|d| format!(" / {d}")).unwrap_or_default()
                )
            })
            .collect();
        let only_one = names.len() == 1;
        let mut schema = json!({
            "type": "object",
            "properties": {
                "connection": {
                    "type": "string",
                    "description": format!(
                        "Name of the database connection. Available: {}{}",
                        descs.join(", "),
                        if only_one {
                            format!(" — use \"{}\"", names[0])
                        } else {
                            String::new()
                        }
                    ),
                    "enum": names
                }
            }
        });
        if !only_one {
            schema["required"] = json!(["connection"]);
        }
        schema
    }

    fn is_read_only(&self) -> bool {
        true
    }

    async fn execute(&self, args: serde_json::Value) -> anyhow::Result<ToolResult> {
        let conn_name = match args["connection"].as_str() {
            Some(n) if !n.is_empty() => n,
            _ => {
                if self.connections.len() == 1 {
                    self.connections[0].name.as_str()
                } else {
                    let available: Vec<&str> =
                        self.connections.iter().map(|c| c.name.as_str()).collect();
                    return Ok(ToolResult {
                        success: false,
                        output: String::new(),
                        error: Some(format!(
                            "Missing 'connection' parameter. Available: {}",
                            available.join(", ")
                        )),
                    });
                }
            }
        };

        let conn_cfg = match self.connections.iter().find(|c| c.name == conn_name) {
            Some(c) => c,
            None => {
                let available: Vec<&str> = self.connections.iter().map(|c| c.name.as_str()).collect();
                return Ok(ToolResult {
                    success: false,
                    output: String::new(),
                    error: Some(format!(
                        "Unknown connection '{}'. Available: {}",
                        conn_name,
                        available.join(", ")
                    )),
                });
            }
        };

        let adapter: Box<dyn crate::db::DbAdapter> = match build_adapter(conn_cfg) {
            Ok(a) => a,
            Err(e) => {
                return Ok(ToolResult {
                    success: false,
                    output: String::new(),
                    error: Some(format!("Failed to connect to '{}': {e}", conn_cfg.name)),
                })
            }
        };

        match adapter.schema().await {
            Ok(schema) => {
                let mut out = format!(
                    "Schema for '{}' ({}){}:\n\n",
                    conn_name,
                    schema.driver,
                    schema.database.as_deref().map(|d| format!(" / {d}")).unwrap_or_default()
                );

                if schema.tables.is_empty() {
                    out.push_str("No tables or collections found.\n");
                } else {
                    for table in &schema.tables {
                        out.push_str(&format!("{} ({}):\n", table.name, table.kind));
                        for col in &table.columns {
                            out.push_str(&format!("  {} {}\n", col.name, col.data_type));
                        }
                        out.push('\n');
                    }
                }

                Ok(ToolResult {
                    success: true,
                    output: out,
                    error: None,
                })
            }
            Err(e) => Ok(ToolResult {
                success: false,
                output: String::new(),
                error: Some(format!("Schema fetch failed for '{}': {e}", conn_name)),
            }),
        }
    }
}
