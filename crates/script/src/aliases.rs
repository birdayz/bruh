//! Ergonomic action namespaces are derived from schemas, never tool-name special cases.
use crate::{Host, Operation};
use bruh_core::execution::CallError;
use serde_json::Value;
use std::{collections::BTreeMap, sync::Arc};

pub(crate) fn identifier(name: &str) -> bool {
    let mut chars = name.chars();
    chars
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_' || c == '$')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '$')
        && ![
            "tools",
            "globalThis",
            "eval",
            "arguments",
            "default",
            "class",
            "function",
            "var",
            "let",
            "const",
            "import",
            "export",
            "return",
            "new",
            "delete",
            "void",
            "typeof",
            "instanceof",
            "in",
            "of",
            "await",
            "yield",
            "super",
            "this",
            "null",
            "true",
            "false",
            "if",
            "else",
            "for",
            "while",
            "switch",
            "case",
            "break",
            "continue",
            "try",
            "catch",
            "finally",
            "throw",
            "do",
            "with",
            "debugger",
            "extends",
            "enum",
            "implements",
            "interface",
            "package",
            "private",
            "protected",
            "public",
            "static",
            "__proto__",
            "constructor",
            "prototype",
        ]
        .contains(&name)
}
/// Add action-shaped operations without changing the original operation's schema.
/// The host still sees the original name and validates the complete injected arguments.
pub(crate) struct Aliases {
    host: Arc<dyn Host>,
    operations: Vec<Operation>,
    routes: BTreeMap<String, (String, String)>,
    mcp_routes: BTreeMap<String, String>,
}
impl Aliases {
    pub(crate) fn new(host: Arc<dyn Host>) -> Self {
        let (operations, routes, mcp_routes) = derive(host.operations());
        Self {
            host,
            operations,
            routes,
            mcp_routes,
        }
    }
}

/// Operations with their action aliases, alias routes, and MCP path routes.
pub(crate) type Derived = (
    Vec<Operation>,
    BTreeMap<String, (String, String)>,
    BTreeMap<String, String>,
);

/// The action aliases a catalog's schemas publish, without a host.
pub(crate) fn derive(mut operations: Vec<Operation>) -> Derived {
    {
        let original = operations.clone();
        let mut routes = BTreeMap::new();
        let mut mcp_routes = BTreeMap::new();
        for op in &original {
            if let Some(mcp) = &op.mcp {
                mcp_routes.insert(
                    format!("mcp.{}.tools.{}", mcp.server, mcp.tool),
                    op.name.clone(),
                );
            }
        }
        for op in original {
            if !identifier(&op.name) {
                continue;
            }
            // Removing a discriminator from arbitrary conditional/reference schemas
            // would require a semantic schema rewrite. Keep those callable through
            // the original operation instead of publishing an inaccurate alias.
            let supported = [
                "type",
                "properties",
                "required",
                "additionalProperties",
                "$defs",
                "definitions",
                "$schema",
                "$id",
                "title",
                "description",
                "default",
                "examples",
                "deprecated",
                "readOnly",
                "writeOnly",
            ];
            if !op
                .input_schema
                .as_object()
                .is_some_and(|schema| schema.keys().all(|key| supported.contains(&key.as_str())))
            {
                continue;
            }
            let Some(actions) = op
                .input_schema
                .pointer("/properties/action/enum")
                .and_then(Value::as_array)
            else {
                continue;
            };
            for action in actions
                .iter()
                .filter_map(Value::as_str)
                .filter(|a| identifier(a))
            {
                let name = format!("{}.{}", op.name, action);
                if operations.iter().any(|op| op.name == name) {
                    continue;
                }
                let mut input_schema = op.input_schema.clone();
                if let Some(properties) = input_schema
                    .get_mut("properties")
                    .and_then(Value::as_object_mut)
                {
                    properties.remove("action");
                }
                if let Some(required) = input_schema
                    .get_mut("required")
                    .and_then(Value::as_array_mut)
                {
                    required.retain(|v| v.as_str() != Some("action"));
                }
                routes.insert(name.clone(), (op.name.clone(), action.to_owned()));
                operations.push(Operation {
                    name,
                    description: format!("{} (action: {action})", op.description),
                    input_schema,
                    output_schema: op.output_schema.clone(),
                    mcp: None,
                    doc: None,
                });
            }
        }
        (operations, routes, mcp_routes)
    }
}
impl Aliases {
    /// Alias name → (parent operation, action).
    pub(crate) fn routes(&self) -> BTreeMap<String, (String, String)> {
        self.routes.clone()
    }
}
#[async_trait::async_trait]
impl Host for Aliases {
    fn operations(&self) -> Vec<Operation> {
        self.operations.clone()
    }
    async fn call(&self, name: &str, args: Value) -> Result<Value, String> {
        self.call_with_details(name, args)
            .await
            .map_err(|e| e.message)
    }

    async fn call_with_details(&self, name: &str, mut args: Value) -> Result<Value, CallError> {
        if let Some((original, action)) = self.routes.get(name) {
            let object = args
                .as_object_mut()
                .ok_or_else(|| "action arguments must be an object".to_owned())?;
            if object.contains_key("action") {
                return Err(CallError::from(
                    "action aliases do not accept an action argument".to_owned(),
                ));
            }
            object.insert("action".into(), Value::String(action.clone()));
            self.host.call_with_details(original, args).await
        } else if let Some(original) = self.mcp_routes.get(name) {
            self.host.call_with_details(original, args).await
        } else {
            self.host.call_with_details(name, args).await
        }
    }
    async fn process(
        &self,
        api: &str,
        request: bruh_core::process_run::Request,
    ) -> Result<bruh_core::process_run::Output, String> {
        self.host.process(api, request).await
    }
    async fn spawn(
        &self,
        api: &str,
        request: bruh_core::process_run::Request,
        pipes: bruh_core::process_run::Pipes,
    ) -> Result<Result<bruh_core::process_run::Spawned, i32>, String> {
        self.host.spawn(api, request, pipes).await
    }
    async fn fs(
        &self,
        request: bruh_core::fs_op::Request,
    ) -> Result<bruh_core::fs_op::Response, bruh_core::fs_op::Error> {
        self.host.fs(request).await
    }
    async fn watch(
        &self,
        path: std::path::PathBuf,
    ) -> Result<bruh_core::fs_op::Watch, bruh_core::fs_op::Error> {
        self.host.watch(path).await
    }
    fn handoffs(&self) -> Option<bruh_core::execution::Handoffs> {
        self.host.handoffs()
    }
    fn cwd(&self) -> Option<std::path::PathBuf> {
        self.host.cwd()
    }
    fn scratchpad(&self) -> Option<std::path::PathBuf> {
        self.host.scratchpad()
    }
}
