use std::{
    convert::Infallible,
    pin::Pin,
    sync::Arc,
    task::{Context, Poll},
};

use serde_json::Value;
use tokio::time::Instant;
use tower::Service as TowerService;
use tower_mcp::{
    JsonRpcError, McpRouter, ResourceBuilder, ResourceTemplateBuilder, RouterRequest,
    RouterResponse,
    protocol::{McpRequest, McpResponse, ReadResourceResult},
};

use super::{App, CALLED_AT};
use crate::{
    Result,
    documents::{self, View},
    items::Id,
    skills,
};

const MIME: &str = "application/json";

/// Reads a URI from before findings were renamed to items. Resumed sessions
/// still hold them.
fn current_form(base: &str) -> String {
    base.replacen("/finding", "/item", 1)
}

fn decode(text: &str) -> Result<String> {
    let mut input = text.bytes();
    let mut output = Vec::with_capacity(text.len());
    while let Some(byte) = input.next() {
        let byte = match byte {
            b'+' => b' ',
            b'%' => {
                let hex = |byte: Option<u8>| {
                    byte.and_then(|byte| char::from(byte).to_digit(16))
                        .map(|value| value as u8)
                        .ok_or("invalid percent encoding in resource query")
                };
                hex(input.next())? * 16 + hex(input.next())?
            }
            _ => byte,
        };
        output.push(byte);
    }
    Ok(String::from_utf8(output)?)
}

/// What the query of an item's URI selects.
fn view(query: &str) -> Result<View> {
    let mut view = View::default();
    for pair in query.split('&').filter(|pair| !pair.is_empty()) {
        let (key, value) = pair
            .split_once('=')
            .ok_or("expected name=value in resource query")?;
        let value = decode(value)?;
        match key {
            "fields" if value.is_empty() => {}
            "fields" => view.select(value.split(',').map(str::to_owned).collect())?,
            "max_chars" => view.max_chars = Some(value.parse()?),
            "comments_limit" | "notes_limit" => view.comments_limit = Some(value.parse()?),
            // An agent can know it from an older build.
            "rechecks_limit" => {}
            _ => return Err(format!("unknown resource query field {key}").into()),
        }
    }
    Ok(view)
}

pub(super) fn templates(mut router: McpRouter, app: &Arc<App>) -> McpRouter {
    for name in documents::SCHEMAS {
        let uri = format!("seguimi://schemas/{name}");
        let resource = ResourceBuilder::new(&uri)
            .name(format!("Seguimi {name} schema"))
            .mime_type(MIME)
            .handler(move || {
                let uri = uri.clone();
                async move {
                    Ok(ReadResourceResult::text_with_mime(
                        uri,
                        documents::named_schema(name).to_string(),
                        MIME,
                    ))
                }
            })
            .build();
        router = router.resource(resource);
    }
    for (name, text) in skills::GUIDES {
        let resource = ResourceBuilder::new(format!("seguimi://skills/{name}"))
            .name(format!("Seguimi {name} guide"))
            .description(skills::description(text))
            .mime_type("text/markdown")
            .text(text);
        router = router.resource(resource);
    }
    let app = app.clone();
    let items = ResourceTemplateBuilder::new("seguimi://items/{id}")
        .name("Item")
        .mime_type(MIME)
        .handler(move |uri, _| {
            let document = app.item_resource(&uri).map_err(tower_mcp::Error::JsonRpc);
            async move {
                let document = document?.to_string();
                Ok(ReadResourceResult::text_with_mime(uri, document, MIME))
            }
        });
    router.resource_template(items)
}

impl App {
    fn item_resource(&self, uri: &str) -> std::result::Result<Value, JsonRpcError> {
        let missing = || JsonRpcError::resource_not_found(uri);
        let (base, query) = uri.split_once('?').unwrap_or((uri, ""));
        let id = Id::from_reference(base).map_err(|_| missing())?;
        let view = view(query).map_err(|error| JsonRpcError::invalid_params(error.to_string()))?;
        self.item_document(id, &view)
            .map_err(|error| internal(&error))?
            .ok_or_else(missing)
    }
}

fn internal(error: &crate::Error) -> JsonRpcError {
    JsonRpcError::internal_error(crate::text::bounded_redaction(&error.to_string(), 1024))
}

#[derive(Clone)]
pub(super) struct Service {
    router: McpRouter,
    app: Arc<App>,
}

impl Service {
    pub(super) fn new(router: McpRouter, app: Arc<App>) -> Self {
        Self { router, app }
    }
}

/// The URI that the router knows a resource by.
fn routed(uri: &str) -> String {
    let (base, query) = uri.split_once('?').unwrap_or((uri, ""));
    let base = current_form(base);
    if matches!(query, "" | "fields=") {
        base
    } else {
        format!("{base}?{query}")
    }
}

enum Request {
    Other,
    /// A call of a tool that no longer exists, and the value of `automatic` for it.
    Retired(&'static str, bool),
    /// The reply keeps the form of the URI.
    Read(String),
}

impl TowerService<RouterRequest> for Service {
    type Response = RouterResponse;
    type Error = Infallible;
    type Future =
        Pin<Box<dyn Future<Output = std::result::Result<Self::Response, Self::Error>> + Send>>;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<std::result::Result<(), Self::Error>> {
        self.router.poll_ready(cx)
    }

    fn call(&mut self, request: RouterRequest) -> Self::Future {
        let mut request = request;
        let operation = match &mut request.inner {
            McpRequest::ReadResource(params) => {
                let uri = routed(&params.uri);
                Request::Read(std::mem::replace(&mut params.uri, uri))
            }
            McpRequest::CallTool(params) => {
                // The name before items were renamed.
                if params.name == "finding" {
                    params.name = "item".into();
                }
                match &*params.name {
                    "pause" => Request::Retired("pause", false),
                    "resume" => Request::Retired("resume", true),
                    _ => Request::Other,
                }
            }
            McpRequest::ListTools(_)
            | McpRequest::ListResources(_)
            | McpRequest::ListResourceTemplates(_) => Request::Other,
            _ => return self.router.call(request),
        };
        let mut router = self.router.clone();
        let app = self.app.clone();
        let answer = async move {
            if matches!(request.inner, McpRequest::CallTool(_))
                && let Some(meta) = request.request_meta()
            {
                app.note_caller(meta);
            }
            app.restore_pending().await;
            let mut response = router.call(request).await?;
            match operation {
                Request::Other => {}
                // A resumed session keeps the tool definitions of an older build.
                Request::Retired(tool, automatic) => {
                    let error = format!(
                        "{tool} no longer exists. Use configure with automatic set to {automatic}."
                    );
                    response.inner = app
                        .respond::<Value>(tool, None, Err(error.into()))
                        .map(McpResponse::CallTool)
                        .map_err(|error| internal(&error.into()));
                }
                Request::Read(uri) => {
                    if let Ok(McpResponse::ReadResource(result)) = &mut response.inner {
                        for content in &mut result.contents {
                            content.uri.clone_from(&uri);
                        }
                    }
                }
            }
            Ok(response)
        };
        Box::pin(CALLED_AT.scope(Instant::now(), answer))
    }
}
