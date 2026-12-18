use crate::openapi::{SwaggerController, SwaggerRoute};
use nest_core::{NestApplication, router::interfaces::resolved_route_interface::ResolvedRoute};
use serde_json::{Value, json};
use std::collections::BTreeMap;

use crate::{
    SwaggerDocumentOptions, native_swagger_path::openapi_path,
    native_swagger_scanner::scanApplication,
};

pub struct SwaggerModule;

impl SwaggerModule {
    /// Scan native Nest controllers, using NestJS operation defaults.
    ///
    /// Pass `None` for default options, or use `SwaggerDocumentOptions`
    /// to register Rust model types and customize the scan.
    #[allow(non_snake_case)]
    pub async fn createDocument(
        app: &NestApplication,
        config: Value,
        options: Option<SwaggerDocumentOptions>,
    ) -> Result<Value, String> {
        app.init().await?;
        let scanned = scanApplication(app, &options.unwrap_or_default(), &config)?;
        Ok(crate::openapi::SwaggerModule::createDocumentFromScanned(
            config, scanned, None,
        ))
    }

    /// Call after setting the prefix, versioning and other routing options.
    /// Optional operation metadata is indexed by (HTTP method, resolved path).
    pub async fn create_document(
        app: &NestApplication,
        mut config: Value,
        metadata: &BTreeMap<(String, String), Value>,
    ) -> Result<Value, String> {
        app.init().await?;
        let mut schemas = serde_json::Map::new();
        let mut controller = SwaggerController::new("/");
        for route in app.getRoutes().iter() {
            if let Some(operation) = document_route(route, metadata, &mut schemas)? {
                controller = controller.with_route(operation);
            }
        }
        if !schemas.is_empty() {
            let target = &mut config["components"]["schemas"];
            if target.is_null() { *target = json!({}); }
            let target = target.as_object_mut().ok_or("expected a schema map")?;
            for (name, schema) in schemas { target.entry(name).or_insert(schema); }
        }
        Ok(crate::openapi::SwaggerModule::createDocument(
            config,
            [controller],
            None,
        ))
    }

    /// Mount the default UI and both raw definitions. Existing callers do not
    /// need to change; use `setupWithOptions` for the fourth NestJS argument.
    pub fn setup(path: &str, app: &NestApplication, document: Value) -> Result<(), String> {
        Self::setupWithOptions(path, app, document, crate::SwaggerSetupOptions::default())
    }

    /// Native counterpart of `setup(path, app, documentOrFactory, options)`.
    /// Register any access-control middleware before mounting Swagger.
    #[allow(non_snake_case)]
    pub fn setupWithOptions(
        path: &str,
        app: &NestApplication,
        document: impl Into<crate::SwaggerDocument>,
        options: crate::SwaggerSetupOptions,
    ) -> Result<(), String> {
        crate::native_swagger_setup::mount(path, app, document.into(), options)
    }
}

fn document_route(
    route: &ResolvedRoute,
    metadata: &BTreeMap<(String, String), Value>,
    schemas: &mut serde_json::Map<String, Value>,
) -> Result<Option<SwaggerRoute>, String> {
    if !matches!(
        route.method.as_str(),
        "GET" | "PUT" | "POST" | "DELETE" | "OPTIONS" | "HEAD" | "PATCH" | "TRACE"
    ) {
        return Ok(None);
    }
    let (path, mut params) = openapi_path(&route.path)?;
    let mut operation = metadata
        .get(&(route.method.clone(), route.path.clone()))
        .cloned()
        .unwrap_or_else(|| json!({}));
    let operation = operation.as_object_mut().ok_or_else(|| {
        format!(
            "OpenAPI metadata for {} {} must be an object",
            route.method, route.path
        )
    })?;
    let default_status = if route.method == "POST" { 201 } else { 200 };
    let status = route.handler.status.unwrap_or(default_status).to_string();
    operation.entry("responses").or_insert_with(|| {
        json!({
            status: {"description": "Success"}
        })
    });
    if !params.is_empty() {
        let declared = operation
            .entry("parameters")
            .or_insert_with(|| json!([]))
            .as_array_mut()
            .ok_or_else(|| {
                format!(
                    "OpenAPI parameters for {} {} must be an array",
                    route.method, route.path
                )
            })?;
        params.retain(|param| {
            !declared
                .iter()
                .any(|other| other["in"] == "path" && other["name"] == param["name"])
        });
        declared.extend(params);
    }
    crate::native_swagger_scanner::apply_crud_models(route, operation, schemas)?;
    Ok(Some(SwaggerRoute::new(
        path,
        &route.method,
        json!(operation),
    )))
}
