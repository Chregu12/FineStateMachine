//! Server-rendered UI, generated from the machine definitions. No client-side
//! scripts; maud escapes all values.
use std::collections::HashMap;

use axum::extract::{Path, Query, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::{get, post};
use axum::{Form, Router};
use chrono::{DateTime, Utc};
use maud::{html, Html, DOCTYPE};
use serde::Deserialize;
use serde_json::{Map, Value};
use uuid::Uuid;

use super::api::classify;
use super::{actor, AppState};
use crate::auth::AuthenticatedUser;
use crate::definition::{FieldType, Machine, Tone};
use crate::engine::{self, Actor, Instance, NewInstance, Offer};
use crate::store::{Command, Filter};

const PAGE_SIZE: i64 = 50;

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/", get(index))
        .route("/style.css", get(style))
        .route("/login", get(login_page).post(login))
        .route("/logout", post(logout))
        .route("/machines/{name}", get(machine_page))
        .route("/instances/{id}", get(instance_page))
        .route("/ui/create", post(create))
        .route("/ui/outbox/requeue", post(requeue))
        .route("/ui/instances/{id}/events/{event}", post(send_event))
}

async fn style() -> impl IntoResponse {
    (
        [(header::CONTENT_TYPE, "text/css; charset=utf-8")],
        include_str!("style.css"),
    )
}

fn layout(state: &AppState, user: Option<&AuthenticatedUser>, body: Html) -> Html {
    html! {
        (DOCTYPE)
        html lang="en" {
            head {
                meta charset="utf-8";
                meta name="viewport" content="width=device-width, initial-scale=1";
                title { "FineStateMachine" }
                link rel="stylesheet" href={ (state.base) "/style.css" };
            }
            body {
                div.shell {
                    @if let Some(user) = user {
                        nav.status-line {
                            a.action-button href=(state.home()) { "Overview" }
                            span.badge { (user.display_name.as_deref().unwrap_or(&user.username)) }
                            span.badge { (user.roles.join(", ")) }
                            @if user.provider != "open" {
                                form method="post" action={ (state.base) "/logout" } { button.action-button { "Log out" } }
                            }
                        }
                    }
                    (body)
                }
            }
        }
    }
}

fn login_form(state: &AppState, message: Option<&str>) -> Html {
    layout(
        state,
        None,
        html! {
            section.hero {
                h1 { "FineStateMachine" }
                form.panel method="post" action={ (state.base) "/login" } {
                    @if let Some(message) = message { p.error { (message) } }
                    input.search type="text" name="username" placeholder="Username"
                        autocomplete="username" required;
                    input.search type="password" name="password" placeholder="Password"
                        autocomplete="current-password" required;
                    button.action-button { "Log in" }
                }
            }
        },
    )
}

async fn login_page(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if state.identify(&headers).await.is_ok() {
        return Redirect::to(state.home()).into_response();
    }
    login_form(&state, None).into_response()
}

#[derive(Deserialize)]
struct Credentials {
    username: String,
    password: String,
}

async fn login(State(state): State<AppState>, Form(form): Form<Credentials>) -> Response {
    match state.login(form.username, form.password).await {
        Ok((_, cookie)) => {
            ([(header::SET_COOKIE, cookie)], Redirect::to(state.home())).into_response()
        }
        Err(error) => (
            StatusCode::UNAUTHORIZED,
            login_form(&state, Some(&error.message)),
        )
            .into_response(),
    }
}

async fn logout(State(state): State<AppState>, headers: HeaderMap) -> Response {
    let cookie = state.sessions.remove(&headers, state.home());
    (
        [(header::SET_COOKIE, cookie)],
        Redirect::to(&format!("{}/login", state.base)),
    )
        .into_response()
}

async fn require(state: &AppState, headers: &HeaderMap) -> Result<AuthenticatedUser, Response> {
    state
        .identify(headers)
        .await
        .map_err(|_| Redirect::to(&format!("{}/login", state.base)).into_response())
}

fn failed(state: &AppState, user: &AuthenticatedUser, error: &engine::Error) -> Response {
    let (status, message) = classify(error);
    let body = html! { section.panel { p.error { (message) } } };
    (status, layout(state, Some(user), body)).into_response()
}

fn time(value: &DateTime<Utc>) -> String {
    value.format("%Y-%m-%d %H:%M:%S UTC").to_string()
}

fn state_badge(definition: Option<&Machine>, state: &str) -> Html {
    let tone = definition.and_then(|m| m.states.get(state)?.tone);
    let class = match tone {
        Some(Tone::Good) => "badge tone-good",
        Some(Tone::Warn) => "badge tone-warn",
        Some(Tone::Bad) => "badge tone-bad",
        None => "badge",
    };
    html! { span class=(class) { (state) } }
}

/// The business key and the first text field, to make rows recognizable.
fn label(definition: Option<&Machine>, instance: &Instance) -> String {
    let text = definition.and_then(|m| {
        m.fields
            .keys()
            .filter(|name| m.key.as_ref() != Some(*name))
            .find_map(|name| instance.context.get(name)?.as_str())
    });
    let parts: Vec<&str> = instance.key.as_deref().into_iter().chain(text).collect();
    if parts.is_empty() {
        instance.id.to_string()
    } else {
        parts.join(" · ")
    }
}

fn instance_rows(state: &AppState, instances: &[Instance]) -> Html {
    html! {
        @if instances.is_empty() { p.small { "Nothing here yet." } }
        @for i in instances {
            div.event-row {
                (state_badge(state.registry.get(&i.machine), &i.state)) " "
                span.badge { (i.machine) } " "
                a href={ (state.base) "/instances/" (i.id) } { strong { (label(state.registry.get(&i.machine), i)) } } " "
                span.small { (time(&i.updated_at)) }
            }
        }
    }
}

async fn index(State(state): State<AppState>, headers: HeaderMap) -> Response {
    let user = match require(&state, &headers).await {
        Ok(user) => user,
        Err(response) => return response,
    };
    let loaded = async {
        let counts = state.store.counts().await?;
        let outbox = state.store.outbox_summary().await?;
        let recent = state
            .store
            .list(&Filter {
                roots_only: true,
                ..Filter::default()
            })
            .await?;
        Ok::<_, engine::Error>((counts, outbox, recent))
    }
    .await;
    let (counts, outbox, recent) = match loaded {
        Ok(loaded) => loaded,
        Err(error) => return failed(&state, &user, &error),
    };

    let body = html! {
        section.hero {
            h1 { "FineStateMachine" }
            @if let Some(outbox) = outbox {
                p.small {
                    "Outbox: " (outbox.pending) " pending, " (outbox.published)
                    " published, " (outbox.dead) " dead"
                }
                @if outbox.dead > 0 && actor(&user).may(&[]) {
                    form method="post" action={ (state.base) "/ui/outbox/requeue" } {
                        button.action-button { "Deliver dead events again" }
                    }
                }
            } @else {
                p.error { "Demo mode: data is lost on restart and no events are sent. Effects do run." }
            }
        }
        div.layout {
            section.panel {
                h2 { "Machines" }
                @for machine in state.registry.iter() {
                    div.event-row {
                        a href={ (state.base) "/machines/" (machine.machine) } { strong { (machine.title()) } }
                        div {
                            @for count in counts.iter().filter(|c| c.machine == machine.machine) {
                                (state_badge(Some(machine), &count.state)) " " (count.count) " "
                            }
                        }
                    }
                }
            }
            section.panel {
                h2 { "Recently changed" }
                (instance_rows(&state, &recent))
            }
        }
    };
    layout(&state, Some(&user), body).into_response()
}

async fn requeue(State(state): State<AppState>, headers: HeaderMap) -> Response {
    let user = match require(&state, &headers).await {
        Ok(user) => user,
        Err(response) => return response,
    };
    if !actor(&user).may(&[]) {
        return failed(
            &state,
            &user,
            &engine::Error::Forbidden("only admin".to_string()),
        );
    }
    match state.store.requeue_dead_letters().await {
        Ok(_) => Redirect::to(state.home()).into_response(),
        Err(error) => failed(&state, &user, &error),
    }
}

fn field_inputs(definition: &Machine, names: &[&str], required: &[&str]) -> Html {
    html! {
        @for name in names {
            @let field = definition.fields.get(*name);
            @let needed = required.iter().any(|r| r == name)
                || field.is_some_and(|f| f.required);
            label.small {
                (name) @if needed { " *" }
                @match field {
                    Some(f) if !f.one_of.is_empty() => {
                        select.search name={ "f." (name) } {
                            @if !needed { option value="" { "" } }
                            @for value in &f.one_of {
                                @let text = value.as_str().map_or_else(|| value.to_string(), str::to_string);
                                option value=(text) { (text) }
                            }
                        }
                    }
                    Some(f) if f.kind == FieldType::Boolean => {
                        select.search name={ "f." (name) } {
                            option value="" { "" }
                            option value="true" { "true" }
                            option value="false" { "false" }
                        }
                    }
                    _ => {
                        input.search name={ "f." (name) } required[needed];
                    }
                }
            }
        }
    }
}

fn create_form(state: &AppState, definition: &Machine, parent: Option<Uuid>) -> Html {
    let names: Vec<&str> = definition
        .fields
        .iter()
        .filter(|(_, field)| !field.internal)
        .map(|(name, _)| name.as_str())
        .collect();
    html! {
        form.toolbar method="post" action={ (state.base) "/ui/create" } {
            input type="hidden" name="request_id" value=(Uuid::new_v4());
            input type="hidden" name="machine" value=(definition.machine);
            @if let Some(parent) = parent { input type="hidden" name="parent" value=(parent); }
            (field_inputs(definition, &names, &[]))
            button.action-button { "Create " (definition.title()) }
        }
    }
}

#[derive(Deserialize)]
struct Page {
    state: Option<String>,
    key: Option<String>,
    #[serde(default)]
    offset: i64,
}

async fn machine_page(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(name): Path<String>,
    Query(page): Query<Page>,
) -> Response {
    let user = match require(&state, &headers).await {
        Ok(user) => user,
        Err(response) => return response,
    };
    let Some(definition) = state.registry.get(&name) else {
        return failed(
            &state,
            &user,
            &engine::Error::NotFound(format!("machine `{name}` not found")),
        );
    };
    let filter = Filter {
        machine: Some(name.clone()),
        state: page.state.clone().filter(|s| !s.is_empty()),
        key: page.key.clone().filter(|k| !k.is_empty()),
        roots_only: false,
        limit: Some(PAGE_SIZE),
        offset: Some(page.offset),
    };
    let instances = match state.store.list(&filter).await {
        Ok(instances) => instances,
        Err(error) => return failed(&state, &user, &error),
    };
    let state_query = filter.state.clone().unwrap_or_default();

    let body = html! {
        section.hero {
            h1 { (definition.title()) }
            p.small { "Initial state: " (definition.initial) }
            @if actor(&user).may(&definition.create_roles) {
                (create_form(&state, definition, None))
            }
        }
        div.layout {
            section.panel {
                h2 { "Instances" }
                @if let Some(key) = &definition.key {
                    form.toolbar method="get" {
                        label.small { (key)
                            input.search name="key" value=(filter.key.as_deref().unwrap_or(""));
                        }
                        button.action-button { "Find" }
                    }
                }
                div.status-line {
                    a.action-button href={ (state.base) "/machines/" (name) } { "all" }
                    @for s in definition.states.keys() {
                        a.action-button href={ (state.base) "/machines/" (name) "?state=" (s) } { (s) }
                    }
                }
                (instance_rows(&state, &instances))
                @if page.offset > 0 {
                    a.action-button href={ (state.base) "/machines/" (name) "?state=" (state_query)
                        "&offset=" ((page.offset - PAGE_SIZE).max(0)) } { "Newer" }
                }
                @if instances.len() as i64 == PAGE_SIZE {
                    a.action-button href={ (state.base) "/machines/" (name) "?state=" (state_query)
                        "&offset=" (page.offset + PAGE_SIZE) } { "Older" }
                }
            }
            section.panel {
                h2 { "Definition" }
                @if let Some(guide) = crate::guide::describe(&state.registry, &name) {
                    details {
                        summary { "How to use it via the API" }
                        pre.mono { (guide) }
                    }
                }
                @if let Some(diagram) = state.registry.mermaid(&name) {
                    details {
                        summary { "Diagram (Mermaid)" }
                        pre.mono { (diagram) }
                    }
                }
                @for t in &definition.transitions {
                    div.event-row {
                        strong { (t.event) } " " (t.from.0.join(", ")) " → " (t.to)
                        div.small {
                            @if t.auto { "automatic" } @else { "roles: " (t.roles.join(", ")) }
                            @if let Some(effect) = &t.effect { " · effect: " (effect.call) }
                        }
                    }
                }
                @for rule in &definition.rollup {
                    div.event-row {
                        "rollup → " strong { (rule.to) }
                        div.small {
                            @if !rule.any.is_empty() { "any child: " (rule.any.join(", ")) " " }
                            @if !rule.all.is_empty() { "all children: " (rule.all.join(", ")) }
                        }
                    }
                }
            }
        }
    };
    layout(&state, Some(&user), body).into_response()
}

fn event_form(state: &AppState, definition: &Machine, instance: &Instance, offer: &Offer) -> Html {
    html! {
        form.toolbar method="post"
            action={ (state.base) "/ui/instances/" (instance.id) "/events/" (offer.event) } {
            input type="hidden" name="request_id" value=(Uuid::new_v4());
            input type="hidden" name="expected_version" value=(instance.version);
            (field_inputs(definition, &offer.data, &offer.require))
            button.action-button { (offer.event) }
        }
    }
}

fn tree_node(state: &AppState, actor: &Actor, tree: &[Instance], node: &Instance) -> Html {
    let definition = state.registry.get(&node.machine);
    let addable: Vec<&Machine> = definition
        .filter(|d| !d.is_terminal(&node.state))
        .map(|d| {
            state
                .registry
                .iter()
                .filter(|child| actor.may(&child.create_roles))
                .filter(|child| {
                    d.rollup
                        .iter()
                        .any(|r| r.children.as_ref() == Some(&child.machine))
                })
                .collect()
        })
        .unwrap_or_default();

    html! {
        div.order-card {
            div.order-head {
                div {
                    span.badge { (node.machine) } " "
                    a href={ (state.base) "/instances/" (node.id) } { strong { (label(definition, node)) } }
                    div.mono { (node.id) " · version " (node.version) }
                }
                (state_badge(definition, &node.state))
            }
            @if let Some(due) = &node.due_at { div.small { "Timeout at " (time(due)) } }
            @for (name, value) in &node.context {
                div.kv { strong { (name) } span.mono { (value) } }
            }
            @if let Some(definition) = definition {
                div.action-bar {
                    @for offer in engine::available(&state.registry, node, actor) {
                        (event_form(state, definition, node, &offer))
                    }
                }
            }
            @if !addable.is_empty() {
                details {
                    summary { "Add child" }
                    @for child in addable { (create_form(state, child, Some(node.id))) }
                }
            }
            @for child in tree.iter().filter(|i| i.parent_id == Some(node.id)) {
                (tree_node(state, actor, tree, child))
            }
        }
    }
}

async fn instance_page(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
) -> Response {
    let user = match require(&state, &headers).await {
        Ok(user) => user,
        Err(response) => return response,
    };
    let detail = match state.store.detail(id).await {
        Ok(detail) => detail,
        Err(error) => return failed(&state, &user, &error),
    };
    let body = html! {
        div.layout {
            section.panel {
                @if let Some(parent) = detail.instance.parent_id {
                    a.action-button href={ (state.base) "/instances/" (parent) } { "Parent" }
                }
                (tree_node(&state, &actor(&user), &detail.tree, &detail.instance))
            }
            section.panel {
                h2 { "History" }
                @for entry in &detail.history {
                    div.event-row {
                        strong { (entry.event) } " " span.badge { (entry.machine) } " "
                        @if let Some(from) = &entry.from { (from) " → " }
                        (entry.to)
                        div.small { (time(&entry.at)) " by " (entry.actor) }
                        @if !entry.data.is_empty() {
                            div.mono { (Value::Object(entry.data.clone())) }
                        }
                    }
                }
            }
        }
    };
    layout(&state, Some(&user), body).into_response()
}

/// Turns the `f.<name>` form fields into typed values; empty ones are left out.
fn values(
    definition: &Machine,
    form: &HashMap<String, String>,
) -> Result<Map<String, Value>, engine::Error> {
    let mut values = Map::new();
    for (key, text) in form {
        let Some(name) = key.strip_prefix("f.") else {
            continue;
        };
        if text.is_empty() {
            continue;
        }
        let value = match definition.fields.get(name).map(|f| f.kind) {
            None | Some(FieldType::String) => Value::String(text.clone()),
            Some(_) => serde_json::from_str(text)
                .map_err(|_| engine::Error::Invalid(format!("`{name}` has an invalid value")))?,
        };
        values.insert(name.to_string(), value);
    }
    Ok(values)
}

fn parse<T: std::str::FromStr>(
    form: &HashMap<String, String>,
    key: &str,
) -> Result<T, engine::Error> {
    form.get(key)
        .and_then(|value| value.parse().ok())
        .ok_or_else(|| engine::Error::Invalid(format!("form field `{key}` is missing")))
}

async fn run_command(
    state: &AppState,
    user: &AuthenticatedUser,
    form: &HashMap<String, String>,
    command: Command,
) -> Result<Response, engine::Error> {
    // Generated when the page was rendered, so a double submit runs once.
    let request_id = parse(form, "request_id")?;
    let id = state
        .store
        .write(&state.registry, request_id, command, &actor(user))
        .await?;
    Ok(Redirect::to(&format!("{}/instances/{id}", state.base)).into_response())
}

async fn create(
    State(state): State<AppState>,
    headers: HeaderMap,
    Form(form): Form<HashMap<String, String>>,
) -> Response {
    let user = match require(&state, &headers).await {
        Ok(user) => user,
        Err(response) => return response,
    };
    let result = async {
        let name: String = parse(&form, "machine")?;
        let definition = state
            .registry
            .get(&name)
            .ok_or_else(|| engine::Error::NotFound(format!("machine `{name}` not found")))?;
        let command = Command::Create {
            parent: form.get("parent").and_then(|p| p.parse().ok()),
            instance: NewInstance {
                machine: name,
                context: values(definition, &form)?,
                children: Vec::new(),
            },
        };
        run_command(&state, &user, &form, command).await
    }
    .await;
    result.unwrap_or_else(|error| failed(&state, &user, &error))
}

async fn send_event(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((id, event)): Path<(Uuid, String)>,
    Form(form): Form<HashMap<String, String>>,
) -> Response {
    let user = match require(&state, &headers).await {
        Ok(user) => user,
        Err(response) => return response,
    };
    let result = async {
        let detail = state.store.detail(id).await?;
        let definition = state
            .registry
            .get(&detail.instance.machine)
            .ok_or_else(|| {
                engine::Error::Invalid(format!("unknown machine `{}`", detail.instance.machine))
            })?;
        let command = Command::Fire {
            id,
            event,
            data: values(definition, &form)?,
            expected_version: Some(parse(&form, "expected_version")?),
        };
        run_command(&state, &user, &form, command).await
    }
    .await;
    result.unwrap_or_else(|error| failed(&state, &user, &error))
}
