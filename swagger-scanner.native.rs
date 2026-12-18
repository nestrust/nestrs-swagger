//! Native application scanner, corresponding to NestJS swagger-scanner / swagger-explorer.
#![allow(non_snake_case)]

use crate::{
    SwaggerDocumentOptions,
    native_swagger_path::openapi_path,
    openapi::constants::decorator_keys::{
        API_CONSUMES, API_EXTENSION, API_HEADERS, API_INCLUDE_ENDPOINT, API_PARAMETERS,
        API_PRODUCES, API_SECURITY, API_WEBHOOK,
    },
    openapi::decorators::api_param_decorator::normalize_parameter_schema,
    openapi::document_builder::{GLOBAL_PARAMETERS, GLOBAL_RESPONSES},
    openapi::interfaces::swagger_document_options_interface::LinkTarget,
};
use nest_core::common::{MetadataValue, route_paramtypes::RouteParamtypes};
use nest_core::{
    NestApplication, VersioningType,
    router::{
        interfaces::resolved_route_interface::ResolvedRoute,
        utils::exclude_route_util::isRouteExcluded,
    },
};
use serde_json::{Map, Value, json};
use std::{
    any::TypeId,
    collections::{HashMap, HashSet},
    sync::Arc,
};

/// Bridge existing Swagger metadata builders to the core `#[SetMetadata]` attribute.
pub fn nativeMetadata(value: Value) -> MetadataValue {
    match value {
        Value::Null => MetadataValue::Null,
        Value::Bool(value) => MetadataValue::Bool(value),
        Value::Number(value) => value
            .as_f64()
            .map_or(MetadataValue::Null, MetadataValue::Number),
        Value::String(value) => MetadataValue::String(value),
        Value::Array(values) => {
            MetadataValue::Array(values.into_iter().map(nativeMetadata).collect())
        }
        Value::Object(values) => MetadataValue::Object(
            values
                .into_iter()
                .map(|(k, v)| (k, nativeMetadata(v)))
                .collect(),
        ),
    }
}

fn jsonMetadata(value: MetadataValue) -> Value {
    match value {
        MetadataValue::Null => Value::Null,
        MetadataValue::Bool(value) => json!(value),
        MetadataValue::Number(value)
            if value.fract() == 0.0 && value.abs() <= 9_007_199_254_740_991.0 =>
        {
            json!(value as i64)
        }
        MetadataValue::Number(value) => json!(value),
        MetadataValue::String(value) => json!(value),
        MetadataValue::Array(values) => {
            Value::Array(values.into_iter().map(jsonMetadata).collect())
        }
        MetadataValue::Object(values) => Value::Object(
            values
                .into_iter()
                .map(|(k, v)| (k, jsonMetadata(v)))
                .collect(),
        ),
    }
}

fn metadataFlag(value: Option<MetadataValue>) -> bool {
    let Some(value) = value.map(jsonMetadata) else {
        return false;
    };
    value
        .as_bool()
        .or_else(|| value["disable"].as_bool())
        .or_else(|| value.get(0).and_then(Value::as_bool))
        .unwrap_or(false)
}

fn primitiveSchema(ty: Option<TypeId>) -> Option<Value> {
    let ty = ty?;
    let kind = if [TypeId::of::<String>(), TypeId::of::<&'static str>()].contains(&ty) {
        "string"
    } else if ty == TypeId::of::<bool>() {
        "boolean"
    } else if [
        TypeId::of::<u8>(),
        TypeId::of::<u16>(),
        TypeId::of::<u32>(),
        TypeId::of::<u64>(),
        TypeId::of::<usize>(),
        TypeId::of::<i8>(),
        TypeId::of::<i16>(),
        TypeId::of::<i32>(),
        TypeId::of::<i64>(),
        TypeId::of::<isize>(),
        TypeId::of::<f32>(),
        TypeId::of::<f64>(),
    ]
    .contains(&ty)
    {
        // TypeScript reflects all of these as Number, not integer.
        "number"
    } else {
        return None;
    };
    Some(json!({"type": kind}))
}

fn reflectedFields(
    route: &ResolvedRoute,
    options: &SwaggerDocumentOptions,
    inferred_paths: Vec<Value>,
) -> (Vec<Value>, Option<Value>) {
    let mut parameters = Vec::new();
    let mut body = None;
    let mut declared: Vec<_> = route.handler.params.iter().collect();
    declared.sort_by_key(|parameter| std::cmp::Reverse(parameter.index));
    for parameter in declared {
        let schema = route
            .handler
            .parameterSchemas
            .get(&parameter.index)
            .or(parameter.schema.as_ref())
            .and_then(|s| s.downcast_ref::<Value>())
            .cloned()
            .or_else(|| primitiveSchema(parameter.metatype))
            .or_else(|| {
                parameter
                    .metatype
                    .and_then(|ty| options.models.get(&ty))
                    .map(|name| json!({"$ref": format!("#/components/schemas/{name}")}))
            });
        let Some(schema) = schema else {
            continue;
        };
        let location = match parameter.kind {
            RouteParamtypes::Param => "path",
            RouteParamtypes::Query => "query",
            RouteParamtypes::Headers => "header",
            RouteParamtypes::Body if parameter.data.is_none() => {
                body = Some(json!({"required":true,"schema":schema}));
                continue;
            }
            _ => continue,
        };
        if let Some(name) = &parameter.data {
            parameters.push(json!({"name":name,"in":location,"required":true,"schema":schema}));
        }
    }
    // NestJS reflects declared parameters, rather than inventing a type or
    // parameter entry for every placeholder in the handler's route pattern.
    parameters
        .retain(|p| p["in"] != "path" || inferred_paths.iter().any(|i| i["name"] == p["name"]));
    (parameters, body)
}

fn arrayMetadata(value: Option<MetadataValue>) -> Vec<Value> {
    match value.map(jsonMetadata) {
        Some(Value::Array(items)) => items,
        _ => Vec::new(),
    }
}

fn combinedMetadata(route: &ResolvedRoute, key: &str) -> Vec<Value> {
    let mut items = arrayMetadata(route.controllerMetadata(key));
    items.extend(arrayMetadata(route.methodMetadata(key)));
    items
}

fn contentTypes(route: &ResolvedRoute, key: &str, inherit_method: bool) -> Vec<String> {
    let method = if inherit_method {
        arrayMetadata(route.methodMetadata(key))
    } else {
        Vec::new()
    };
    let items = if method.is_empty() {
        arrayMetadata(route.controllerMetadata(key))
    } else {
        method
    };
    let mut types = Vec::new();
    for item in items {
        if let Some(name) = item.as_str()
            && !types.iter().any(|value| value == name)
        {
            types.push(name.to_owned());
        }
    }
    if types.is_empty() {
        types.push("application/json".into());
    }
    types
}

fn applyParameter(base: &mut Value, extra: Value) {
    let (Some(base), Value::Object(mut extra)) = (base.as_object_mut(), extra) else {
        return;
    };
    if extra.contains_key("content") {
        base.remove("schema");
    } else if let Some(Value::Object(schema)) = extra.get_mut("schema") {
        base.remove("content");
        if let Some(Value::Object(mut previous)) = base.remove("schema") {
            previous.append(schema);
            *schema = previous;
        }
    }
    base.extend(extra);
}

fn sameParameter(left: &Value, right: &Value) -> bool {
    left["name"] == right["name"] && left["in"] == right["in"]
}

fn wrapContent(item: &mut Value, types: Vec<String>, properties: &[&str]) {
    let Some(item) = item.as_object_mut() else {
        return;
    };
    if item.contains_key("content") {
        for key in properties {
            item.remove(*key);
        }
        return;
    }
    let media: Map<String, Value> = properties
        .iter()
        .filter_map(|key| item.remove(*key).map(|value| ((*key).to_owned(), value)))
        .collect();
    if !media.is_empty() {
        item.insert(
            "content".into(),
            Value::Object(
                types
                    .into_iter()
                    .map(|name| (name, Value::Object(media.clone())))
                    .collect(),
            ),
        );
    }
}

// Native metadata names registered model types instead of embedding JavaScript
// constructors. Convert only primitives or known registered names and keep
// an explicit schema/content object authoritative.
fn attachDeclaredSchema(object: &mut Map<String, Value>, options: &SwaggerDocumentOptions) {
    let declared = object.remove("type");
    let is_array = object
        .remove("isArray")
        .and_then(|value| value.as_bool())
        .unwrap_or(false);
    if object.contains_key("schema") || object.contains_key("content") {
        return;
    }
    let Some(declared) = declared else { return };
    let (name, array) = if let Some(items) = declared.as_array() {
        (items.first().and_then(Value::as_str), true)
    } else {
        (declared.as_str(), is_array)
    };
    let schema = match name {
        Some("Number" | "number") => json!({"type":"number"}),
        Some("String" | "string") => json!({"type":"string"}),
        Some("Boolean" | "boolean") => json!({"type":"boolean"}),
        Some("Object" | "object") => json!({"type":"object"}),
        Some("integer") => json!({"type":"integer"}),
        Some(name) if options.schemas.contains_key(name) => {
            json!({"$ref":format!("#/components/schemas/{name}")})
        }
        _ => return,
    };
    object.insert(
        "schema".into(),
        if array {
            json!({"type":"array","items":schema})
        } else {
            schema
        },
    );
}

fn documentedInputs(
    route: &ResolvedRoute,
    options: &SwaggerDocumentOptions,
    inferred_paths: Vec<Value>,
    global_parameters: &[Value],
) -> (Vec<Value>, Option<Value>) {
    let (mut parameters, mut body) = reflectedFields(route, options, inferred_paths);
    let mut explicit_parameters = arrayMetadata(route.methodMetadata(API_PARAMETERS));
    let matches_explicit = |param: &Value, extra: &Value| {
        sameParameter(param, extra) || (param["in"] == "body" && extra["in"] == "body")
    };
    for extra in arrayMetadata(route.controllerMetadata(API_PARAMETERS)) {
        if !explicit_parameters
            .iter()
            .any(|param| matches_explicit(param, &extra))
        {
            explicit_parameters.push(extra);
        }
    }
    for extra in global_parameters {
        if !explicit_parameters
            .iter()
            .any(|param| matches_explicit(param, extra))
            && !parameters.iter().any(|param| sameParameter(param, extra))
            && !(extra["in"] == "body" && body.is_some())
        {
            explicit_parameters.push(extra.clone());
        }
    }
    // Like the explorer, an explicit body declaration replaces implicit
    // reflection rather than mixing unrelated DTO fields into a schema.
    if explicit_parameters
        .iter()
        .any(|param| param["in"] == "body")
    {
        body = None;
    }
    for explicit in explicit_parameters {
        let Value::Object(mut explicit) = explicit else {
            continue;
        };
        if explicit.get("in").and_then(Value::as_str) == Some("body") {
            attachDeclaredSchema(&mut explicit, options);
        } else {
            normalize_parameter_schema(&mut explicit);
        }
        let mut explicit = Value::Object(explicit);
        if explicit["in"] == "body" {
            if let Some(object) = explicit.as_object_mut() {
                object.remove("in");
                object.remove("name");
                object.remove("isArray");
                object.remove("type");
            }
            if let Some(body) = &mut body {
                applyParameter(body, explicit);
            } else {
                body = Some(explicit);
            }
            continue;
        }
        if let Some(previous) = parameters.iter_mut().find(|p| sameParameter(p, &explicit)) {
            applyParameter(previous, explicit);
        } else {
            parameters.push(explicit);
        }
    }
    if let Some(body) = &mut body {
        wrapContent(
            body,
            contentTypes(route, API_CONSUMES, true),
            &["schema", "examples", "encoding"],
        );
    }
    let mut headers = arrayMetadata(route.controllerMetadata(API_HEADERS));
    for parameter in &mut parameters {
        if let Some(index) = headers.iter().position(|h| sameParameter(h, parameter)) {
            let mut header = headers.remove(index);
            applyParameter(&mut header, parameter.take());
            *parameter = header;
        }
    }
    headers.extend(parameters);
    (headers, body)
}

fn controllerName(qualified: &str) -> &str {
    qualified
        .split('<')
        .next()
        .unwrap_or(qualified)
        .rsplit("::")
        .next()
        .unwrap_or(qualified)
}

fn includedControllers(
    app: &NestApplication,
    options: &SwaggerDocumentOptions,
) -> Result<Option<HashSet<usize>>, String> {
    if options.include.is_empty() {
        // All modules are already represented in the native route table.
        return Ok(None);
    }
    let container = app.getApplicationContext().container();
    let modules = container.getModules();
    let _read = modules.tryGraphRead()?;
    let core = container.getInternalCoreModuleRef();
    let mut selected = HashSet::new();
    for module in modules
        .values()
        .into_iter()
        .filter(|m| options.include.contains(m.metatype()))
    {
        selected.extend(
            module
                .controllers()
                .iter()
                .map(|(_, w)| Arc::as_ptr(w) as usize),
        );
        if options.deepScanRoutes {
            let imports = module.imports();
            // Explicit imports precede the internal core boundary; implicit
            // global imports are bound afterwards by the native scanner.
            let explicit_boundary = core
                .as_ref()
                .and_then(|core| imports.iter().position(|other| Arc::ptr_eq(other, core)))
                .unwrap_or(0);
            for (offset, imported) in imports.iter().enumerate() {
                if !imported.isGlobal() || offset < explicit_boundary {
                    selected.extend(
                        imported
                            .controllers()
                            .iter()
                            .map(|(_, w)| Arc::as_ptr(w) as usize),
                    );
                }
            }
        }
    }
    Ok(Some(selected))
}

pub(crate) fn scanApplication(
    app: &NestApplication,
    options: &SwaggerDocumentOptions,
    config: &Value,
) -> Result<Value, String> {
    use crate::openapi::decorators::helpers::{
        API_EXCLUDE_CONTROLLER, API_EXCLUDE_ENDPOINT, API_OPERATION, API_RESPONSE, API_TAGS,
    };
    let cfg = app.getConfig();
    let prefix = cfg.getGlobalPrefix();
    let prefix = format!("/{}", prefix.trim_matches('/'));
    let exclusions = cfg.getGlobalPrefixOptions().exclude;
    let versioning = cfg.getVersioningOptions();
    let mut schemas = options.schemas.clone();
    let mut paths = json!({});
    let mut link_targets = HashMap::new();
    let mut shared_security: HashMap<(String, String), Vec<Option<Vec<Value>>>> = HashMap::new();
    let globals = config[GLOBAL_PARAMETERS]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let mut global_responses = config[GLOBAL_RESPONSES]
        .as_object()
        .cloned()
        .unwrap_or_default();
    mapResponses(&mut global_responses, options, &["application/json".into()]);
    let mut webhook_paths = json!({});
    let mut named_webhooks: Vec<(String, Option<String>, String, Value)> = Vec::new();
    let included = includedControllers(app, options)?;
    let routes = app.getRoutes();
    let routeKey = |r: &ResolvedRoute| {
        (
            r.instanceWrapper
                .as_ref()
                .map_or(0, |wrapper| Arc::as_ptr(wrapper) as usize),
            r.methodName.clone(),
            r.method.clone(),
        )
    };
    let mut route_counts = HashMap::new();
    for route in routes.iter() {
        route_counts
            .entry(routeKey(route))
            .or_insert((0usize, 0usize))
            .0 += 1;
    }
    for route in routes.iter() {
        let Some(wrapper) = &route.instanceWrapper else {
            continue;
        };
        if included
            .as_ref()
            .is_some_and(|items| !items.contains(&(Arc::as_ptr(wrapper) as usize)))
        {
            continue;
        }
        let controller = controllerName(&wrapper.name);
        let (route_count, route_index) = route_counts
            .get_mut(&routeKey(route))
            .expect("counted route");
        let index = *route_index;
        *route_index += 1;
        if (options.onlyIncludeDecoratedEndpoints
            && !metadataFlag(route.methodMetadata(API_INCLUDE_ENDPOINT)))
            || metadataFlag(route.controllerMetadata(API_EXCLUDE_CONTROLLER))
            || metadataFlag(route.methodMetadata(API_EXCLUDE_ENDPOINT))
            || !matches!(
                route.method.as_str(),
                "GET"
                    | "POST"
                    | "PUT"
                    | "PATCH"
                    | "DELETE"
                    | "OPTIONS"
                    | "HEAD"
                    | "TRACE"
                    | "ALL"
                    | "SEARCH"
                    | "QUERY"
                    | "PROPFIND"
                    | "PROPPATCH"
                    | "MKCOL"
                    | "COPY"
                    | "MOVE"
                    | "LOCK"
                    | "UNLOCK"
            )
        {
            continue;
        }
        let mut resolved = route.path.as_str();
        if options.ignoreGlobalPrefix
            && prefix != "/"
            && !isRouteExcluded(
                &exclusions,
                route.rawPath.as_deref().unwrap_or(resolved),
                &route.method,
            )
        {
            if let Some(rest) = resolved
                .strip_prefix(&prefix)
                .filter(|p| p.is_empty() || p.starts_with('/'))
            {
                resolved = if rest.is_empty() { "/" } else { rest };
            }
        }
        let (path, inferred_paths) = openapi_path(resolved)?;
        let version = versioning.as_ref().and_then(|v| {
            let value = route.version.as_ref()?.iter().find_map(Option::as_deref)?;
            Some(match &v.strategy {
                VersioningType::Uri => format!("v{value}"),
                VersioningType::UriPrefix(prefix) => {
                    format!("{}{value}", prefix.as_deref().unwrap_or(""))
                }
                _ => value.to_owned(),
            })
        });
        let version_count = versioning
            .as_ref()
            .filter(|v| {
                matches!(
                    v.strategy,
                    VersioningType::Uri | VersioningType::UriPrefix(_)
                )
            })
            .and_then(|_| {
                route
                    .methodVersion
                    .as_ref()
                    .or(route.controllerVersion.as_ref())
            })
            .map_or(0, |versions| {
                versions.iter().filter(|v| v.is_some()).count()
            });
        let method_key = if *route_count > 1 && *route_count != version_count {
            format!("{}[{index}]", route.methodName)
        } else {
            route.methodName.clone()
        };
        let all = route.method == "ALL";
        let operation_version = if all && (*route_count <= 1 || version_count == 0) {
            None
        } else {
            version.as_deref()
        };
        let id = options.operationIdFactory.as_ref().map_or_else(
            || {
                operation_version.map_or_else(
                    || format!("{controller}_{method_key}"),
                    |v| format!("{controller}_{method_key}_{v}"),
                )
            },
            |factory| factory(controller, &method_key, operation_version),
        );
        let status = route
            .handler
            .status
            .unwrap_or(if route.method == "POST" { 201 } else { 200 })
            .to_string();
        let mut responses = responseEntries(route.controllerMetadata(API_RESPONSE));
        let mut method_responses = responseEntries(route.methodMetadata(API_RESPONSE));
        let has_explicit_success = method_responses
            .keys()
            .any(|key| key.parse::<u16>().map_or(true, |code| code < 400));
        if !has_explicit_success && !method_responses.contains_key(&status) {
            let explicit_model = route
                .handler
                .controller
                .and_then(|id| options.responseModels.get(&(id, route.methodName.clone())));
            let response = if let Some((model, is_array)) = explicit_model {
                Some(json!({"description":"","type":model,"isArray":is_array}))
            } else if options.inferResponseTypes {
                match route.methodMetadata("nest:swaggerResponseTypeName") {
                    Some(MetadataValue::String(name)) => inferredResponseSchema(&name, options, 0)
                        .map(|schema| json!({"description":"","schema":schema})),
                    _ => None,
                }
            } else {
                None
            };
            if let Some(response) = response {
                method_responses.insert(status.clone(), response);
            }
        }
        if method_responses.is_empty() {
            method_responses.insert(status, json!({"description":""}));
        }
        mapResponses(
            &mut responses,
            options,
            &contentTypes(route, API_PRODUCES, false),
        );
        mapResponses(
            &mut method_responses,
            options,
            &contentTypes(route, API_PRODUCES, true),
        );
        responses.extend(method_responses);
        let responses = global_responses
            .iter()
            .map(|(status, response)| (status.clone(), response.clone()))
            .chain(responses)
            .collect::<Map<_, _>>();

        let (parameters, body) = documentedInputs(route, options, inferred_paths, globals);
        let mut operation =
            json!({"operationId":&id,"parameters":parameters,"responses":responses});
        if let Some(body) = body {
            operation["requestBody"] = body;
        }
        let security = combinedMetadata(route, API_SECURITY);
        if !security.is_empty() || route.methodMetadata(API_SECURITY).is_some() {
            operation["security"] = json!(security);
        }
        for metadata in [
            route.controllerMetadata(API_EXTENSION),
            route.methodMetadata(API_EXTENSION),
        ]
        .into_iter()
        .flatten()
        .map(jsonMetadata)
        {
            if let Value::Object(extensions) = metadata {
                operation.as_object_mut().expect("operation object").extend(
                    extensions
                        .into_iter()
                        .filter(|(name, _)| name.starts_with("x-")),
                );
            }
        }
        let tags = route.controllerMetadata(API_TAGS).map(jsonMetadata);
        let mut tags = tags.and_then(|t| t.as_array().cloned()).unwrap_or_default();
        if tags.is_empty() && options.autoTagControllers {
            tags.push(json!(
                controller.strip_suffix("Controller").unwrap_or(controller)
            ));
        }
        if let Some(Value::Array(method_tags)) = route.methodMetadata(API_TAGS).map(jsonMetadata) {
            for tag in method_tags {
                if !tags.contains(&tag) {
                    tags.push(tag);
                }
            }
        }
        if !tags.is_empty() {
            operation["tags"] = json!(tags);
        }
        if let Some(Value::Object(mut metadata)) =
            route.methodMetadata(API_OPERATION).map(jsonMetadata)
        {
            metadata.entry("summary").or_insert_with(|| json!(""));
            operation
                .as_object_mut()
                .expect("operation is an object")
                .extend(metadata);
        }
        apply_crud_models(route, operation.as_object_mut().ok_or("expected a route operation")?, &mut schemas)?;
        let method_name = route.method.to_ascii_lowercase();
        let methods: &[&str] = if all {
            &[
                "get", "post", "put", "delete", "patch", "options", "head", "search", "query",
            ]
        } else {
            &[method_name.as_str()]
        };
        let webhook = route.methodMetadata(API_WEBHOOK).map(jsonMetadata);
        for &method in methods {
            let mut operation = operation.clone();
            // ApiOperation can override even the suffixed ID from @All.
            if all
                && operation["operationId"] == id
                && !route
                    .methodMetadata(API_OPERATION)
                    .map(jsonMetadata)
                    .is_some_and(|meta| meta.get("operationId").is_some())
            {
                operation["operationId"] = json!(format!("{id}_{method}"));
            }
            if let Some(ty) = route.handler.controller
                && let Some(operation_id) = operation["operationId"].as_str()
            {
                link_targets
                    .entry((ty, route.methodName.clone()))
                    .or_insert_with(|| (controller.to_owned(), operation_id.to_owned()));
            }
            let name = match webhook.as_ref() {
                Some(Value::Bool(true)) => Some((
                    route.methodName.clone(),
                    Some(format!("{controller}_{}", route.methodName)),
                )),
                Some(Value::String(name)) if !name.is_empty() => Some((name.clone(), None)),
                _ => None,
            };
            if let Some((name, qualified)) = name {
                webhook_paths[&path][method] = operation.clone();
                named_webhooks.push((name, qualified, method.to_owned(), operation));
            } else {
                // As in SwaggerTransformer's keyBy, scan order selects the
                // operation when the same method/path is shared by handlers.
                shared_security
                    .entry((path.clone(), method.to_owned()))
                    .or_default()
                    .push(operation["security"].as_array().cloned());
                paths[&path][method] = operation;
            }
        }
    }
    let global_security = config["security"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    for ((path, method), security) in shared_security {
        if security.len() <= 1 || security.iter().all(Option::is_none) {
            continue;
        }
        let effective = security
            .iter()
            .map(|security| security.as_deref().unwrap_or(global_security));
        let anonymous = |requirement: &Value| requirement.as_object().is_some_and(Map::is_empty);
        let allows_anonymous = effective
            .clone()
            .all(|requirements| requirements.is_empty() || requirements.iter().any(anonymous));
        let mut merged = Vec::new();
        for requirement in effective.flatten() {
            if (allows_anonymous || !anonymous(requirement)) && !merged.contains(requirement) {
                merged.push(requirement.clone());
            }
        }
        if !merged.is_empty() {
            paths[path][method]["security"] = json!(merged);
        }
    }
    let mut qualifiers: HashMap<&str, HashSet<Option<&str>>> = HashMap::new();
    for (name, qualified, _, _) in &named_webhooks {
        qualifiers
            .entry(name)
            .or_default()
            .insert(qualified.as_deref());
    }
    let mut webhooks = json!({});
    for (name, qualified, method, operation) in &named_webhooks {
        let key = if qualifiers[name.as_str()].len() > 1 {
            qualified.as_ref().unwrap_or(name)
        } else {
            name
        };
        webhooks[key][method] = operation.clone();
    }
    let model_links = resolveModelLinks(options, &link_targets);
    for paths in [&mut paths, &mut webhooks, &mut webhook_paths] {
        addModelLinks(paths, &model_links);
    }
    let mut scanned = json!({"paths":paths,"components":{"schemas":schemas}});
    if !named_webhooks.is_empty() {
        scanned["webhooks"] = webhooks;
        scanned["webhookPaths"] = webhook_paths;
    }
    Ok(scanned)
}

/// The builder-based API has no route reflection, but can still inherit
/// explicit document-wide parameters and responses.
pub(crate) fn applyGlobalsToScanned(scanned: &mut Value, config: &Value) {
    if config.get(GLOBAL_PARAMETERS).is_none() && config.get(GLOBAL_RESPONSES).is_none() {
        return;
    }
    let mut options = SwaggerDocumentOptions::default();
    if let Some(schemas) = config["components"]["schemas"].as_object() {
        options.schemas = schemas.clone();
    }
    let globals = config[GLOBAL_PARAMETERS]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let mut responses = config[GLOBAL_RESPONSES]
        .as_object()
        .cloned()
        .unwrap_or_default();
    mapResponses(&mut responses, &options, &["application/json".into()]);
    let Some(paths) = scanned.get_mut("paths").and_then(Value::as_object_mut) else {
        return;
    };
    for path in paths.values_mut().filter_map(Value::as_object_mut) {
        for operation in path.values_mut().filter_map(Value::as_object_mut) {
            if !responses.is_empty() {
                let mut merged = responses.clone();
                if let Some(Value::Object(local)) = operation.get("responses") {
                    merged.extend(local.clone());
                }
                operation.insert("responses".into(), Value::Object(merged));
            }
            if !globals.is_empty() {
                let parameters = operation.entry("parameters").or_insert_with(|| json!([]));
                if let Some(parameters) = parameters.as_array_mut() {
                    for default in globals {
                        if !parameters
                            .iter()
                            .any(|actual| sameParameter(actual, default))
                        {
                            let mut parameter = default.clone();
                            if let Some(object) = parameter.as_object_mut() {
                                normalize_parameter_schema(object);
                                parameters.push(parameter);
                            }
                        }
                    }
                }
            }
        }
    }
}

fn responseEntries(metadata: Option<MetadataValue>) -> Map<String, Value> {
    match metadata.map(jsonMetadata) {
        Some(Value::Object(entries)) => entries,
        _ => Map::new(),
    }
}

fn mapResponses(
    responses: &mut Map<String, Value>,
    options: &SwaggerDocumentOptions,
    types: &[String],
) {
    for response in responses.values_mut() {
        if let Some(object) = response.as_object_mut() {
            attachDeclaredSchema(object, options);
        }
        wrapContent(response, types.to_vec(), &["schema", "example", "examples"]);
    }
}

// Match canonical names emitted by the macro rather than comparing short
// spellings, which can collide across modules, crates, and type aliases.
fn inferredResponseSchema(
    name: &str,
    options: &SwaggerDocumentOptions,
    depth: u8,
) -> Option<Value> {
    if depth >= 16 {
        return None;
    }
    if let Some(model) = options.modelTypeNames.get(name) {
        return Some(json!({"$ref":format!("#/components/schemas/{model}")}));
    }
    fn unwrap<'a>(name: &'a str, sample: &str) -> Option<&'a str> {
        let (prefix, _) = sample.split_once('<')?;
        name.strip_prefix(prefix)?
            .strip_prefix('<')?
            .strip_suffix('>')
    }
    if let Some(inner) = unwrap(name, std::any::type_name::<nest_core::Json<()>>()) {
        return inferredResponseSchema(inner, options, depth + 1);
    }
    if let Some(inner) = unwrap(name, std::any::type_name::<Vec<()>>()) {
        let schema = inferredResponseSchema(inner, options, depth + 1)?;
        return Some(json!({"type":"array","items":schema}));
    }
    if let Some(inner) = unwrap(name, std::any::type_name::<Result<(), ()>>()) {
        let mut nested = 0i32;
        for (index, ch) in inner.char_indices() {
            match ch {
                '<' | '[' | '(' => nested += 1,
                '>' | ']' | ')' => nested -= 1,
                ',' if nested == 0 => {
                    return inferredResponseSchema(inner[..index].trim(), options, depth + 1);
                }
                _ => {}
            }
        }
    }
    let kind = match name {
        "alloc::string::String" | "&str" => "string",
        "bool" => "boolean",
        "u8" | "u16" | "u32" | "u64" | "u128" | "usize" | "i8" | "i16" | "i32" | "i64" | "i128"
        | "isize" | "f32" | "f64" => "number",
        _ => return None,
    };
    Some(json!({"type":kind}))
}

fn resolveModelLinks(
    options: &SwaggerDocumentOptions,
    targets: &HashMap<(TypeId, String), (String, String)>,
) -> HashMap<String, Map<String, Value>> {
    let mut links: HashMap<String, Map<String, Value>> = HashMap::new();
    let referenced = options
        .propertyLinks
        .iter()
        .filter_map(|(model, field, target)| {
            options
                .defaultGetters
                .get(target)
                .map(|target| (model, field, target))
        });
    let direct = options
        .directLinks
        .iter()
        .map(|(model, field, target)| (model, field, target));
    for (
        model,
        field,
        LinkTarget {
            controller,
            method,
            route_param,
        },
    ) in referenced.chain(direct)
    {
        if let Some((controller_name, operation_id)) = targets.get(&(*controller, method.clone())) {
            let name = options.linkNameFactory.as_ref().map_or_else(
                || format!("{controller_name}_{method}_from_{field}"),
                |factory| factory(controller_name, method, field),
            );
            let pointer = field.replace('~', "~0").replace('/', "~1");
            links.entry(model.clone()).or_default().insert(name, json!({
                "operationId":operation_id, "parameters":{route_param:format!("$response.body#/{pointer}")}
            }));
        }
    }
    links
}

fn addModelLinks(paths: &mut Value, links: &HashMap<String, Map<String, Value>>) {
    if links.is_empty() {
        return;
    }
    let Some(paths) = paths.as_object_mut() else {
        return;
    };
    for item in paths.values_mut().filter_map(Value::as_object_mut) {
        for operation in item.values_mut() {
            let Some(responses) = operation
                .get_mut("responses")
                .and_then(Value::as_object_mut)
            else {
                continue;
            };
            for response in responses.values_mut().filter_map(Value::as_object_mut) {
                let models = response
                    .get("content")
                    .and_then(Value::as_object)
                    .into_iter()
                    .flat_map(|content| content.values())
                    .filter_map(|media| {
                        media["schema"]["$ref"]
                            .as_str()
                            .or_else(|| media["schema"]["items"]["$ref"].as_str())
                            .and_then(|reference| reference.strip_prefix("#/components/schemas/"))
                    });
                let mut generated = Map::new();
                for model in models {
                    if let Some(entries) = links.get(model) {
                        generated.extend(entries.clone());
                    }
                }
                if !generated.is_empty() {
                    if let Some(Value::Object(explicit)) = response.shift_remove("links") {
                        generated.extend(explicit);
                    }
                    response.insert("links".into(), Value::Object(generated));
                }
            }
        }
    }
}

// The bridge is metadata-only: Swagger does not depend on the CRUD runtime.
pub(crate) fn apply_crud_models(
    route: &ResolvedRoute,
    operation: &mut serde_json::Map<String, Value>,
    schemas: &mut serde_json::Map<String, Value>,
) -> Result<(), String> {
    let Some(MetadataValue::String(raw)) = route.methodMetadata("crud:openapi") else {
        return Ok(());
    };
    let models: Value = serde_json::from_str(&raw).map_err(|err| format!("Invalid CRUD metadata: {err}"))?;
    let status = route.handler.status.unwrap_or(if route.method == "POST" { 201 } else { 200 });
    merge_crud_models(&models, status, operation, schemas)
}

fn merge_crud_models(
    models: &Value,
    status: u16,
    operation: &mut serde_json::Map<String, Value>,
    schemas: &mut serde_json::Map<String, Value>,
) -> Result<(), String> {
    for kind in ["request", "response"] {
        let model = &models[kind];
        if model.is_null() || (kind == "response" && status == 204) {
            continue;
        }
        let name = model["name"].as_str().ok_or("Missing CRUD schema name")?;
        let components = model["schemas"].as_object().ok_or("Missing CRUD components")?;
        if !components.contains_key(name) {
            return Err(format!("Missing CRUD component {name}"));
        }
        for (key, schema) in components {
            if let Some(existing) = schemas.get(key) {
                if existing != schema {
                    return Err(format!("Conflicting CRUD component {key}"));
                }
            } else {
                schemas.insert(key.clone(), schema.clone());
            }
        }
        let escaped = name.replace('~', "~0").replace('/', "~1");
        let content = json!({"application/json":{"schema":{"$ref":format!("#/components/schemas/{escaped}")}}});
        if kind == "request" {
            operation.entry("requestBody").or_insert_with(|| json!({"required":true,"content":content}));
        } else if let Some(responses) = operation.get_mut("responses").and_then(Value::as_object_mut) {
            let entry = responses.entry(status.to_string()).or_insert_with(|| json!({"description":"Success"}));
            if let Some(response) = entry.as_object_mut() {
                if !response.contains_key("$ref") {
                    response.entry("content").or_insert(content);
                }
            }
        }
    }
    Ok(())
}

#[cfg(test)]
#[test]
fn crud_models_preserve_explicit_content_and_no_content_status() {
    let model = json!({"name":"Row","schemas":{"Row":{"type":"object"}}});
    let models = json!({"request":model,"response":model});
    let mut schemas = serde_json::Map::new();
    let mut op = json!({"responses":{"201":{"description":"Created","content":{"text/plain":{}}}}});
    merge_crud_models(&models, 201, op.as_object_mut().unwrap(), &mut schemas).unwrap();
    assert_eq!(op["requestBody"]["content"]["application/json"]["schema"]["$ref"], "#/components/schemas/Row");
    assert_eq!(op["responses"]["201"]["content"], json!({"text/plain":{}}));
    let mut empty = json!({"responses":{"204":{}}});
    merge_crud_models(&models, 204, empty.as_object_mut().unwrap(), &mut schemas).unwrap();
    assert!(empty["responses"]["204"].get("content").is_none());
}
