use std::{
    cmp::Reverse,
    collections::{HashMap, hash_map::DefaultHasher},
    convert::Infallible,
    hash::{Hash, Hasher},
    pin::Pin,
    sync::{Arc, Mutex, OnceLock},
    task::{Context, Poll},
    time::Duration,
};

use serde_json::Value;
use tower::Service as TowerService;
use tower_mcp::{
    JsonRpcError, McpRouter, NotificationSender, ResourceBuilder, ResourceTemplateBuilder,
    RouterRequest, RouterResponse, ServerNotification,
    protocol::{EmptyResult, McpRequest, McpResponse, ReadResourceResult, ResourceDefinition},
};
use uuid::Uuid;

use super::{App, page_limit};
use crate::{
    Result,
    documents::{self, ItemsIndex, Summary, View},
    findings::{ITEMS, Id},
    skills,
    state::Definition,
};

const MIME: &str = "application/json";
const MAX_SUBSCRIPTIONS: usize = 256;
const MAX_LISTED_ITEMS: usize = 50;

/// Reads a URI from before findings were renamed to items. Resumed sessions
/// still hold them.
fn current_form(base: &str) -> String {
    base.replacen("/finding", "/item", 1)
}

#[derive(Clone, Copy)]
pub(super) enum Uri {
    Item(Id),
    Follower(Uuid),
    Index(Uuid),
}

impl std::str::FromStr for Uri {
    type Err = &'static str;

    fn from_str(uri: &str) -> std::result::Result<Self, Self::Err> {
        let uri = &current_form(uri);
        if let Some(id) = uri.strip_prefix(ITEMS) {
            return Ok(Self::Item(id.parse()?));
        }
        let invalid = "invalid seguimi resource URI";
        let path = uri.strip_prefix("seguimi://followers/").ok_or(invalid)?;
        let (id, index) = path
            .strip_suffix("/items")
            .map_or((path, false), |id| (id, true));
        let follower: Uuid = id.parse().map_err(|_| invalid)?;
        if id != follower.to_string() {
            return Err(invalid);
        }
        Ok(if index {
            Self::Index(follower)
        } else {
            Self::Follower(follower)
        })
    }
}

impl Uri {
    fn follower(self) -> Uuid {
        match self {
            Self::Item(id) => id.follower,
            Self::Follower(id) | Self::Index(id) => id,
        }
    }

    fn uri(self) -> String {
        match self {
            Self::Item(id) => id.uri(),
            Self::Follower(id) => format!("seguimi://followers/{id}"),
            Self::Index(id) => format!("seguimi://followers/{id}/items"),
        }
    }

    fn document(
        self,
        app: &App,
        definition: &Definition,
        options: &Options,
    ) -> Result<Option<Value>> {
        match self {
            Self::Item(id) => Ok(definition
                .findings
                .get(&id.index)
                .map(|record| record.document(id, &definition.target.key, &options.view))),
            Self::Follower(id) => {
                let live = app.live.lock().unwrap();
                Ok(Some(options.view.apply(app.describe_follower(
                    definition,
                    live.followers.get(&id),
                    true,
                )?)))
            }
            Self::Index(id) => {
                let after = options.after.as_deref().map(str::parse::<Id>).transpose()?;
                if after.is_some_and(|after| after.follower != id) {
                    return Err("after must identify an item of this follower".into());
                }
                let start = after.map_or(0, |after| after.index + 1);
                let mut entries = definition.findings.range(start..);
                let items = entries
                    .by_ref()
                    .take(page_limit(options.limit)?)
                    .map(|(&index, record)| Summary::new(definition.finding_id(index), record))
                    .collect::<Vec<_>>();
                let next_after = if entries.next().is_some() {
                    items.last().map(|summary| summary.id.clone())
                } else {
                    None
                };
                Ok(Some(serde_json::to_value(ItemsIndex {
                    follower: id,
                    items,
                    next_after,
                    update_cursor: definition.update_count(),
                })?))
            }
        }
    }
}

#[derive(Default)]
struct Options {
    view: View,
    limit: Option<usize>,
    after: Option<String>,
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

impl Options {
    fn parse(uri: Uri, query: &str) -> Result<Self> {
        let mut options = Self::default();
        for pair in query.split('&').filter(|pair| !pair.is_empty()) {
            let (key, value) = pair
                .split_once('=')
                .ok_or("expected name=value in resource query")?;
            let value = decode(value)?;
            match (key, uri) {
                ("fields", _) if value.is_empty() => {}
                ("fields", Uri::Item(_) | Uri::Follower(_)) => {
                    let schema = match uri {
                        Uri::Item(_) => "item",
                        _ => "follower",
                    };
                    let fields = value.split(',').map(str::to_owned).collect();
                    options.view.select(schema, fields)?;
                }
                ("max_chars", Uri::Item(_) | Uri::Follower(_)) => {
                    options.view.max_chars = Some(value.parse()?);
                }
                ("comments_limit" | "notes_limit", Uri::Item(_)) => {
                    options.view.comments_limit = Some(value.parse()?)
                }
                // An agent can know it from an older build.
                ("rechecks_limit", Uri::Item(_)) => {}
                ("limit", Uri::Index(_)) => {
                    options.limit = Some(value.parse()?);
                }
                ("after", Uri::Index(_)) => {
                    options.after = Some(value);
                }
                _ => {
                    return Err(format!("unsupported or unknown resource query field {key}").into());
                }
            }
        }
        Ok(options)
    }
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
    for (name, pattern) in [
        ("Item", "seguimi://items/{id}"),
        ("Follower", "seguimi://followers/{follower_id}"),
        ("Items index", "seguimi://followers/{follower_id}/items"),
    ] {
        let app = app.clone();
        let template = ResourceTemplateBuilder::new(pattern)
            .name(name)
            .mime_type(MIME)
            .handler(move |uri, _| {
                let app = app.clone();
                async move {
                    let missing =
                        || tower_mcp::Error::JsonRpc(JsonRpcError::resource_not_found(&uri));
                    let key = uri.parse().map_err(|_| missing())?;
                    let document = app
                        .resource_document(key, &Options::default())
                        .map_err(|error| tower_mcp::Error::JsonRpc(internal(&error)))?
                        .ok_or_else(missing)?;
                    Ok(ReadResourceResult::text_with_mime(
                        uri,
                        document.to_string(),
                        MIME,
                    ))
                }
            });
        router = router.resource_template(template);
    }
    router
}

#[derive(Default)]
pub(super) struct Subscriptions {
    sender: OnceLock<NotificationSender>,
    entries: Mutex<HashMap<String, Subscription>>,
}

struct Subscription {
    uri: Uri,
    options: Options,
    snapshot: Option<u64>,
}

fn snapshot(document: &Value) -> u64 {
    let mut hasher = DefaultHasher::new();
    document.hash(&mut hasher);
    hasher.finish()
}

impl App {
    fn resource_document(&self, uri: Uri, options: &Options) -> Result<Option<Value>> {
        self.store
            .get(uri.follower())?
            .map_or(Ok(None), |definition| {
                uri.document(self, &definition, options)
            })
    }

    fn listed_resources(&self, all: bool, resources: &mut Vec<ResourceDefinition>) -> Result<()> {
        let registrations = self.registrations()?;
        let current = Self::current(&registrations).ok().flatten();
        let live = self.live.lock().unwrap();
        let mut findings = Vec::new();
        for id in self.store.ids()? {
            let Some(definition) = self.store.get_readable(id) else {
                continue;
            };
            let worker = live.followers.get(&id);
            if !self.visible(all, current, &definition, worker) {
                continue;
            }
            resources.push(resource(Uri::Follower(id), format!("Follower {id}")));
            resources.push(resource(Uri::Index(id), format!("Items index {id}")));
            if worker.is_some_and(super::Live::active) {
                findings.extend(definition.findings.iter().map(|(&index, record)| {
                    (
                        record.created_at(),
                        definition.finding_id(index),
                        record.finding.title.clone(),
                    )
                }));
            }
        }
        findings.sort_unstable_by_key(|(at, id, _)| Reverse((*at, id.index, id.follower)));
        resources.extend(
            findings
                .into_iter()
                .take(MAX_LISTED_ITEMS)
                .map(|(_, id, title)| resource(Uri::Item(id), title)),
        );
        Ok(())
    }

    fn change_subscription(
        &self,
        uri: &str,
        subscribe: bool,
    ) -> std::result::Result<(), JsonRpcError> {
        let missing = || JsonRpcError::resource_not_found(uri);
        let (base, query) = uri.split_once('?').unwrap_or((uri, ""));
        let key: Uri = base.parse().map_err(|_| missing())?;
        let options = Options::parse(key, query)
            .map_err(|error| JsonRpcError::invalid_params(error.to_string()))?;
        let mut entries = self.resources.entries.lock().unwrap();
        if !subscribe && entries.remove(uri).is_some() {
            return Ok(());
        }
        let document = self
            .resource_document(key, &options)
            .map_err(|error| internal(&error))?
            .ok_or_else(missing)?;
        if subscribe && !entries.contains_key(uri) {
            if entries.len() >= MAX_SUBSCRIPTIONS {
                return Err(JsonRpcError::invalid_params(
                    "seguimi resource subscription limit reached",
                ));
            }
            entries.insert(
                uri.to_owned(),
                Subscription {
                    uri: key,
                    options,
                    snapshot: Some(snapshot(&document)),
                },
            );
        }
        Ok(())
    }

    pub(super) fn refresh_subscriptions(&self) {
        let Some(sender) = self.resources.sender.get() else {
            return;
        };
        let mut entries = self.resources.entries.lock().unwrap();
        let mut definitions = HashMap::new();
        for (uri, entry) in &mut *entries {
            let definition = definitions
                .entry(entry.uri.follower())
                .or_insert_with(|| self.store.get(entry.uri.follower()));
            let Ok(definition) = definition else {
                continue;
            };
            let current = definition
                .as_ref()
                .and_then(|definition| {
                    entry
                        .uri
                        .document(self, definition, &entry.options)
                        .ok()
                        .flatten()
                })
                .as_ref()
                .map(snapshot);
            if current != entry.snapshot
                && sender
                    .try_send(ServerNotification::ResourceUpdated { uri: uri.clone() })
                    .is_ok()
            {
                entry.snapshot = current;
            }
        }
    }

    pub(super) fn notify_resource_list(&self) {
        if let Some(sender) = self.resources.sender.get() {
            let _ = sender.try_send(ServerNotification::ResourcesListChanged);
        }
    }

    pub(super) async fn watch_subscriptions(&self) {
        // In-process commits wake this loop. Hooks are separate processes and
        // publish their changes through the same atomic files.
        let mut timer = tokio::time::interval(Duration::from_millis(200));
        timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                _ = timer.tick() => {},
                () = self.store.changed() => {},
                () = self.store.list_changed() => self.notify_resource_list(),
            }
            self.refresh_subscriptions();
        }
    }
}

fn resource(uri: Uri, name: String) -> ResourceDefinition {
    ResourceDefinition {
        uri: uri.uri(),
        name,
        title: None,
        description: None,
        mime_type: Some(MIME.into()),
        icons: None,
        size: None,
        annotations: None,
        meta: None,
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
        if let Some(sender) = router.notification_sender() {
            let _ = app.resources.sender.set(sender.clone());
        }
        Self { router, app }
    }
}

fn default_static_view(base: &str, query: &str) -> bool {
    matches!(query, "" | "fields=")
        && (base
            .strip_prefix("seguimi://schemas/")
            .is_some_and(|name| documents::SCHEMAS.contains(&name))
            || base
                .strip_prefix("seguimi://skills/")
                .is_some_and(|name| skills::GUIDES.iter().any(|guide| guide.0 == name)))
}

fn static_base(uri: &str) -> Option<String> {
    let (base, query) = uri.split_once('?').unwrap_or((uri, ""));
    let base = current_form(base);
    default_static_view(&base, query).then_some(base)
}

enum Request {
    Other,
    /// A call of a tool that no longer exists, and the value of `automatic` for it.
    Retired(&'static str, bool),
    List(bool),
    ReadQuery(String, Uri, String),
    /// A read under another form of the URI, which the reply keeps.
    StaticRead(String),
    Subscribe(String),
    Unsubscribe(String),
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
            McpRequest::ListResources(params) => {
                // The protocol reserves the cursor as the only opaque list argument.
                let all = params.cursor.as_deref() == Some("all");
                if all {
                    params.cursor = None;
                }
                Request::List(all)
            }
            McpRequest::ReadResource(params) => {
                let raw = params.uri.clone();
                let (base, query) = raw.split_once('?').unwrap_or((&raw, ""));
                let current = current_form(base);
                let operation = match base.parse::<Uri>() {
                    Ok(uri) if raw != base => {
                        Request::ReadQuery(raw.clone(), uri, query.to_owned())
                    }
                    Ok(_) => Request::StaticRead(raw.clone()),
                    Err(_) if default_static_view(&current, query) => {
                        Request::StaticRead(raw.clone())
                    }
                    Err(_) => Request::Other,
                };
                if !matches!(operation, Request::Other) {
                    params.uri = current;
                }
                operation
            }
            McpRequest::SubscribeResource(params) => {
                if let Some(base) = static_base(&params.uri) {
                    params.uri = base;
                    Request::Other
                } else {
                    Request::Subscribe(params.uri.clone())
                }
            }
            McpRequest::UnsubscribeResource(params) => {
                if let Some(base) = static_base(&params.uri) {
                    params.uri = base;
                    Request::Other
                } else {
                    Request::Unsubscribe(params.uri.clone())
                }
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
            McpRequest::ListTools(_) | McpRequest::ListResourceTemplates(_) => Request::Other,
            _ => return self.router.call(request),
        };
        let mut router = self.router.clone();
        let app = self.app.clone();
        Box::pin(async move {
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
                Request::StaticRead(uri) => {
                    if let Ok(McpResponse::ReadResource(result)) = &mut response.inner {
                        for content in &mut result.contents {
                            content.uri.clone_from(&uri);
                        }
                    }
                }
                Request::List(all) => {
                    if let Ok(McpResponse::ListResources(page)) = &mut response.inner
                        && let Err(error) = app.listed_resources(all, &mut page.resources)
                    {
                        response.inner = Err(internal(&error));
                    }
                }
                Request::ReadQuery(raw, uri, query) => {
                    if matches!(response.inner, Ok(McpResponse::ReadResource(_))) {
                        response.inner = Options::parse(uri, &query)
                            .map_err(|error| JsonRpcError::invalid_params(error.to_string()))
                            .and_then(|options| {
                                app.resource_document(uri, &options).map_err(|error| {
                                    JsonRpcError::invalid_params(error.to_string())
                                })
                            })
                            .and_then(|document| {
                                document.ok_or_else(|| JsonRpcError::resource_not_found(&raw))
                            })
                            .map(|document| {
                                McpResponse::ReadResource(ReadResourceResult::text_with_mime(
                                    raw,
                                    document.to_string(),
                                    MIME,
                                ))
                            });
                    }
                }
                Request::Subscribe(ref uri) | Request::Unsubscribe(ref uri) => {
                    // Tower-mcp 0.30 only accepts static resources here. Keep
                    // its lifecycle and protocol checks, then handle runtime
                    // URIs after its static lookup returns resource not found.
                    let missing = JsonRpcError::resource_not_found(uri);
                    if response.inner.as_ref().is_err_and(|error| {
                        error.code == missing.code && error.data == missing.data
                    }) {
                        let subscribe = matches!(operation, Request::Subscribe(_));
                        response.inner = app.change_subscription(uri, subscribe).map(|()| {
                            if subscribe {
                                McpResponse::SubscribeResource(EmptyResult {})
                            } else {
                                McpResponse::UnsubscribeResource(EmptyResult {})
                            }
                        });
                    }
                }
            }
            Ok(response)
        })
    }
}
