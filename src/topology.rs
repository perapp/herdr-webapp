//! Shared machine topology edits. JSON is edited in place, never round-tripped
//! through the desktop structs (which would discard unknown root/node fields).
use crate::{
    Shared,
    auth::{ApiError, error},
};
use axum::{
    Json,
    extract::State,
    http::{HeaderMap, StatusCode},
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::HashSet;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Request {
    action: String,
    on: Option<String>,
    space: Option<String>,
    tab: Option<String>,
    pane: Option<String>,
    name: Option<String>,
    folder: Option<String>,
    direction: Option<String>,
    version: u64,
}
fn bad(message: impl Into<String>) -> ApiError {
    error(StatusCode::BAD_REQUEST, message)
}
fn unsupported(message: impl Into<String>) -> ApiError {
    error(StatusCode::UNPROCESSABLE_ENTITY, message)
}
fn rpc_error(e: anyhow::Error) -> ApiError {
    // Core::call preserves the JSON RPC error as its display string.
    let message = e.to_string();
    let conflict = serde_json::from_str::<Value>(&message)
        .ok()
        .is_some_and(|v| v.pointer("/data/kind").and_then(Value::as_str) == Some("conflict"));
    error(
        if conflict {
            StatusCode::CONFLICT
        } else {
            StatusCode::BAD_GATEWAY
        },
        message,
    )
}
fn check_version(result: &Value, expected: u64) -> Result<(), ApiError> {
    let actual = result["version"]
        .as_u64()
        .ok_or_else(|| unsupported("doc.get returned no valid version"))?;
    if actual != expected {
        return Err(error(
            StatusCode::CONFLICT,
            format!(
                "Layout changed: requested version {expected}, current {actual}; refresh before retrying"
            ),
        ));
    }
    if result.get("value").is_none() {
        return Err(unsupported("doc.get returned no value"));
    }
    Ok(())
}

pub async fn handle(
    State(app): State<Shared>,
    headers: HeaderMap,
    Json(body): Json<Request>,
) -> Result<Json<Value>, ApiError> {
    app.auth.require(&headers)?;
    app.auth.same_origin(&headers, false)?;
    body.validate()?;
    // An edit is several Core calls (read, start or end programs, write, label).
    // The relay drops this handler after its request timeout and a browser may
    // simply go away; stopping halfway would leave a started shell without a
    // pane, or ended programs still in the layout. The edit therefore runs to
    // completion in its own task, whether or not anyone still awaits the reply.
    tokio::spawn(async move { edit(&app, &body).await })
        .await
        .unwrap_or_else(|_| {
            Err(error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "The layout edit stopped unexpectedly; its outcome is unknown. Refresh before retrying",
            ))
        })
}
async fn edit(app: &Shared, body: &Request) -> Result<Json<Value>, ApiError> {
    let read = app
        .core
        .call("doc.get", json!({"name":"herdr-app","on":body.on}))
        .await
        .map_err(rpc_error)?;
    check_version(&read, body.version)?;
    let mut doc = if read["value"].is_null() {
        json!({"spaces":[]})
    } else {
        read["value"].clone()
    };
    validate_document(&doc)?;
    if body.action.starts_with("close-") {
        return close(app, body, doc).await;
    }
    // Plan against a placeholder first: missing targets, invalid geometry and
    // unsupported schemas must fail BEFORE a program is started.
    let mut plan = Plan::new(body);
    place(&mut doc.clone(), body, &plan, "topology-preview")?;
    let mut terminal = None;
    if plan.creates_terminal {
        // Herdr's "follow": a new tab, pane or split starts where the pane it
        // comes from is now, not where the space was made. An explicit folder wins.
        let follow = body.folder.is_none();
        let mut cwd = match &body.folder {
            Some(folder) => folder.clone(),
            None => {
                let live = match follow_terminal(&doc, body) {
                    Some(t) => {
                        let address = match &body.on {
                            Some(machine) => format!("{machine}/{t}"),
                            None => t,
                        };
                        // A pane whose program is gone simply has nowhere to follow.
                        app.core
                            .call("terminal.get", json!({"terminal":address}))
                            .await
                            .ok()
                            .and_then(|v| {
                                v.pointer("/foreground/cwd")
                                    .and_then(Value::as_str)
                                    .filter(|s| !s.is_empty())
                                    .map(str::to_owned)
                            })
                    }
                    None => None,
                };
                live.unwrap_or_else(|| {
                    spaces(&doc)
                        .iter()
                        .find(|s| s["id"].as_str() == body.space.as_deref())
                        .and_then(|s| s["folder"].as_str())
                        .unwrap_or("")
                        .to_owned()
                })
            }
        };
        // No grouping labels here! Desktop reconcile adopts labeled orphans and
        // can create a conflicting unnamed tab before our CAS reaches core.
        let start = |cwd: &str| {
            json!({
                "on":body.on,"cwd":cwd,"no_parent":true,"no_notify":true,"keep":true,
                "env":{"TERM":"xterm-256color","TERM_PROGRAM":"herdr-webapp","COLORTERM":"truecolor"}
            })
        };
        let mut run = app.core.call("terminal.run", start(&cwd)).await;
        // Like desktop: an inherited folder that no longer exists gets one retry in
        // the machine's home. A holder timeout may still have made a terminal.
        if let Err(e) = &run
            && follow
            && !cwd.is_empty()
            && error_kind(e).as_deref() == Some("spawn_failed")
            && !format!("{e:#}").contains("the holder did not answer")
        {
            cwd.clear();
            run = app.core.call("terminal.run", start(&cwd)).await;
        }
        let run = run.map_err(|e| error(StatusCode::BAD_GATEWAY, format!("terminal.run failed; outcome may be unknown. No automatic retry or cleanup: {e}")))?;
        let address = run["address"].as_str().filter(|s| !s.is_empty()).ok_or_else(|| error(StatusCode::BAD_GATEWAY,"terminal.run returned no address; a terminal may be orphaned. Refresh terminals; no automatic cleanup"))?.to_owned();
        let local = local_terminal(&address, body.on.as_deref()).map_err(|e| {
            error(
                e.0,
                format!("{}; orphan terminal {address}; not killed", e.1),
            )
        })?;
        terminal = Some(address);
        plan.terminal = Some(local);
    }
    // Preview already checked the exact edit. A failure is one of two kinds:
    // `Err(true)`: the new program is definitely not in the layout (Core refused
    // the write as a version conflict, or the edit no longer fits the document
    // someone else wrote meanwhile); `Err(false)`: the write's outcome is unknown
    // (timeout, transport error, malformed reply).
    let local = plan.terminal.clone().unwrap_or_else(|| "unused".into());
    let mut version = body.version;
    let mut conflicts = 0;
    let mut outcome = place(&mut doc, body, &plan, &local).map_err(|e| (true, e));
    while outcome.is_ok() {
        outcome = match app
            .core
            .call(
                "doc.set",
                json!({"name":"herdr-app","on":body.on,"version":version,"value":doc}),
            )
            .await
            .map_err(rpc_error)
        {
            Ok(written) => match written["version"].as_u64() {
                Some(written) => {
                    version = written;
                    break;
                }
                None => Err((
                    false,
                    error(
                        StatusCode::BAD_GATEWAY,
                        "doc.set returned no version; write outcome unknown",
                    ),
                )),
            },
            Err(e) if e.0 != StatusCode::CONFLICT => Err((false, e)),
            // Nothing was started: the client refreshes and decides again.
            Err(e) if terminal.is_none() || conflicts == 3 => Err((true, e)),
            // The desktop app wrote the document while the program was starting.
            // Like close, place the same terminal in the newer document rather
            // than strand a running shell that no pane shows.
            Err(_) => {
                conflicts += 1;
                replan(app, body, &plan, &local)
                    .await
                    .map(|(newer, value)| {
                        version = newer;
                        doc = value;
                    })
                    .map_err(|e| (true, e))
            }
        };
    }
    if let Err((unplaced, ApiError(status, message))) = outcome {
        let Some(t) = &terminal else {
            return Err(error(status, message));
        };
        // Never kill after an ambiguous write: the pane may exist.
        if !unplaced {
            return Err(error(
                status,
                format!(
                    "{message}; possible orphan terminal {t} (on {:?}); left running, not killed. Refresh document and terminals before retrying",
                    body.on
                ),
            ));
        }
        // Kept and unlabelled, it would run unseen forever: end what we started.
        return Err(error(
            status,
            match app.core.call("terminal.kill", json!({"terminal":t})).await {
                Err(e) if error_kind(&e).as_deref() != Some("not_found") => format!(
                    "{message}; the layout was not changed, but orphan terminal {t} (on {:?}) could not be ended: {e}. Refresh document and terminals before retrying",
                    body.on
                ),
                _ => format!(
                    "{message}; the layout was not changed and the terminal started for it ({t}) was ended. Refresh before retrying"
                ),
            },
        ));
    }
    let mut reply = json!({"on":body.on,"version":version,"value":doc,"space":plan.space,"tab":plan.tab,"pane":plan.pane,"terminal":terminal});
    if let Some(address) = terminal {
        // keep:true is required for desktop's lost-program shell replacement.
        // Labels remain useful for later reconciliation, but only after commit.
        // Private desktop active/focused/view documents are never changed.
        if let Err(e) = app
            .core
            .call(
                "terminal.label",
                json!({"terminal":address,"labels":{
                    "herdr.space":plan.space,"herdr.tab":plan.tab,"herdr.seen":"0"
                }}),
            )
            .await
        {
            reply["warning"] = format!("Layout committed, but terminal labels failed: {e}. Do not repeat the creation; refresh first").into();
        }
    }
    Ok(Json(reply))
}
/// The exact edit Core will be asked to store, checked the way Core and the
/// desktop app will read it.
fn place(doc: &mut Value, r: &Request, p: &Plan, terminal: &str) -> Result<(), ApiError> {
    apply(doc, r, p, terminal)?;
    validate_document(doc)?;
    if doc.to_string().len() > 1024 * 1024 {
        return Err(unsupported(
            "Edited layout exceeds Core's 1 MiB document limit",
        ));
    }
    Ok(())
}
/// After a definite conflict: the same edit, same IDs and same terminal, against
/// whatever the document is now. Every failure here leaves the layout untouched.
async fn replan(
    app: &Shared,
    body: &Request,
    plan: &Plan,
    terminal: &str,
) -> Result<(u64, Value), ApiError> {
    let read = app
        .core
        .call("doc.get", json!({"name":"herdr-app","on":body.on}))
        .await
        .map_err(rpc_error)?;
    let version = read["version"]
        .as_u64()
        .ok_or_else(|| unsupported("doc.get returned no valid version"))?;
    let mut doc = if read["value"].is_null() {
        json!({"spaces":[]})
    } else {
        read["value"].clone()
    };
    validate_document(&doc)?;
    place(&mut doc, body, plan, terminal).map_err(|ApiError(_, message)| {
        error(
            StatusCode::CONFLICT,
            format!("Layout changed while the terminal was starting: {message}"),
        )
    })?;
    Ok((version, doc))
}

impl Request {
    fn validate(&self) -> Result<(), ApiError> {
        if !matches!(
            self.action.as_str(),
            "rename-space"
                | "rename-tab"
                | "new-space"
                | "new-tab"
                | "new-pane"
                | "split"
                | "close-space"
                | "close-tab"
                | "close-pane"
        ) {
            return Err(bad("Unknown topology action"));
        }
        for id in [
            self.on.as_deref(),
            self.space.as_deref(),
            self.tab.as_deref(),
            self.pane.as_deref(),
        ]
        .into_iter()
        .flatten()
        {
            if !valid_id(id) {
                return Err(bad(
                    "Machine and topology IDs must be nonempty, machine-local, and contain no slash or control characters",
                ));
            }
        }
        if self.action != "new-space" && self.space.is_none() {
            return Err(bad("space is required"));
        }
        if matches!(
            self.action.as_str(),
            "rename-tab" | "new-pane" | "split" | "close-tab" | "close-pane"
        ) && self.tab.is_none()
        {
            return Err(bad("tab is required"));
        }
        if matches!(self.action.as_str(), "split" | "close-pane") && self.pane.is_none() {
            return Err(bad("pane is required"));
        }
        if self.action.starts_with("close-") && (self.name.is_some() || self.folder.is_some()) {
            return Err(bad("name and folder are not valid for close actions"));
        }
        if self.action.starts_with("rename-") && self.name.is_none() {
            return Err(bad("name is required"));
        }
        if self
            .name
            .as_ref()
            .is_some_and(|n| n.len() > 4096 || n.chars().any(char::is_control))
        {
            return Err(bad("Invalid name"));
        }
        if self
            .folder
            .as_ref()
            .is_some_and(|n| n.len() > 32768 || n.contains('\0'))
        {
            return Err(bad("Invalid folder"));
        }
        if self
            .direction
            .as_deref()
            .is_some_and(|s| !matches!(s, "right" | "down"))
        {
            return Err(bad("direction must be right or down"));
        }
        if self.action != "split" && self.direction.is_some() {
            return Err(bad("direction is only valid for split"));
        }
        if self.action != "new-space" && self.action != "new-tab" && self.folder.is_some() {
            return Err(bad("folder is only valid for new-space or new-tab"));
        }
        Ok(())
    }
}
fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 256
        && !id.contains('/')
        && !id.chars().any(|c| c.is_control() || c.is_whitespace())
}
fn fresh(prefix: &str) -> String {
    format!("{prefix}{}", uuid::Uuid::new_v4().simple())
}
struct Plan {
    creates_terminal: bool,
    space: String,
    tab: String,
    pane: String,
    container: String,
    terminal: Option<String>,
}
impl Plan {
    fn new(r: &Request) -> Self {
        Self {
            creates_terminal: matches!(
                r.action.as_str(),
                "new-space" | "new-tab" | "new-pane" | "split"
            ),
            space: if r.action == "new-space" {
                fresh("sp")
            } else {
                r.space.clone().unwrap_or_default()
            },
            tab: if matches!(r.action.as_str(), "new-space" | "new-tab") {
                fresh("tb")
            } else {
                r.tab.clone().unwrap_or_default()
            },
            pane: fresh("p"),
            container: fresh("n"),
            terminal: None,
        }
    }
}
fn local_terminal(address: &str, on: Option<&str>) -> Result<String, ApiError> {
    let local = match on {
        Some(machine) => address
            .strip_prefix(&format!("{machine}/"))
            .unwrap_or(address),
        None => address,
    };
    if !valid_id(local) {
        return Err(unsupported(
            "Core returned a terminal address for a different machine",
        ));
    }
    Ok(local.to_owned())
}
/// The terminal a new tab, pane or split follows: the pane the client names
/// (the one being split, or the viewer's focused pane) when it is a terminal
/// inside the target, else the target's first terminal.
fn follow_terminal(doc: &Value, r: &Request) -> Option<String> {
    if !matches!(r.action.as_str(), "new-tab" | "new-pane" | "split") {
        return None;
    }
    let space = spaces(doc)
        .iter()
        .find(|s| s["id"].as_str() == r.space.as_deref())?;
    let roots: Vec<&Value> = space
        .get("tabs")
        .and_then(Value::as_array)?
        .iter()
        .filter(|t| r.action == "new-tab" || t["id"].as_str() == r.tab.as_deref())
        .filter_map(|t| t.get("root"))
        .collect();
    let named = r.pane.as_deref().and_then(|pane| {
        roots
            .iter()
            .find_map(|root| find_node(root, pane))
            .and_then(|n| n.pointer("/content/terminal"))
            .and_then(Value::as_str)
            .map(str::to_owned)
    });
    named.or_else(|| {
        let mut all = Vec::new();
        for root in roots {
            collect_terminals(root, &mut all);
        }
        all.into_iter().next()
    })
}
fn spaces(doc: &Value) -> &[Value] {
    doc.get("spaces")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[])
}
fn apply(doc: &mut Value, r: &Request, p: &Plan, terminal: &str) -> Result<(), ApiError> {
    let pane = json!({"id":p.pane,"type":"block","content":{"terminal":terminal}});
    let tab = json!({"id":p.tab,"name":if r.action=="new-tab" {r.name.as_deref().unwrap_or("")} else {""},"root":{"id":p.tab,"type":"row","children":[pane.clone()]}});
    if !doc.as_object().unwrap().contains_key("spaces") {
        doc["spaces"] = json!([]);
    }
    let ss = doc["spaces"].as_array_mut().unwrap();
    if r.action == "new-space" {
        ss.push(json!({"id":p.space,"name":r.name.as_deref().unwrap_or(""),"folder":r.folder.as_deref().unwrap_or(""),"tabs":[tab]}));
        return Ok(());
    }
    let space = ss
        .iter_mut()
        .find(|s| s["id"] == p.space)
        .ok_or_else(|| bad("Space not found on this machine"))?;
    if r.action == "rename-space" {
        space["name"] = r.name.clone().unwrap().into();
        return Ok(());
    }
    if space.get("tabs").is_none() {
        space["tabs"] = json!([]);
    }
    let tabs = space["tabs"].as_array_mut().unwrap();
    if r.action == "new-tab" {
        tabs.push(tab);
        return Ok(());
    }
    let tab = tabs
        .iter_mut()
        .find(|t| t["id"] == p.tab)
        .ok_or_else(|| bad("Tab not found in requested space"))?;
    if r.action == "rename-tab" {
        tab["name"] = r.name.clone().unwrap().into();
        return Ok(());
    }
    if r.action == "new-pane" {
        if tab.get("root").is_none() {
            tab["root"] = json!({"id":p.container,"type":"row","children":[pane]});
        } else {
            let root = &mut tab["root"];
            if matches!(root["type"].as_str(), Some("row" | "column")) {
                root["children"].as_array_mut().unwrap().push(pane);
            } else {
                // Keep blocks/stacks and opaque fields intact inside their new slot.
                let mut old = root.take();
                let size = old.as_object_mut().unwrap().remove("size");
                *root = json!({"id":p.container,"type":"row","children":[old,pane]});
                if let Some(size) = size {
                    root["size"] = size;
                }
            }
        }
        return Ok(());
    }
    let root = tab
        .get_mut("root")
        .ok_or_else(|| bad("Tab has no pane to split"))?;
    if !split(
        root,
        r.pane.as_deref().unwrap(),
        if r.direction.as_deref() == Some("down") {
            "column"
        } else {
            "row"
        },
        &pane,
        &p.container,
    ) {
        return Err(bad(
            "Pane not found or is not a terminal/mod block in requested tab",
        ));
    }
    Ok(())
}
fn splittable(node: &Value) -> bool {
    node["type"] == "block"
        && (node["content"].get("terminal").is_some() || node["content"].get("mod").is_some())
}
/// Desktop Node::split geometry: reuse same-axis parent and halve the target
/// weight, otherwise wrap and move the slot size onto the new container.
fn split(node: &mut Value, target: &str, axis: &str, new: &Value, container: &str) -> bool {
    if node["type"] == axis
        && let Some(children) = node.get_mut("children").and_then(Value::as_array_mut)
        && let Some(i) = children
            .iter()
            .position(|c| c["id"] == target && splittable(c))
    {
        let share = children[i]
            .pointer("/size/weight")
            .and_then(Value::as_f64)
            .unwrap_or(1.0);
        if children[i].pointer("/size/px").is_none() {
            // Preserve extensions inside a size object too.
            if children[i].get("size").is_none_or(Value::is_null) {
                children[i]["size"] = json!({});
            }
            children[i]["size"]["weight"] = json!(share / 2.0);
        }
        let mut new = new.clone();
        new["size"] = json!({"weight":share/2.0});
        children.insert(i + 1, new);
        return true;
    }
    if node["id"] == target && splittable(node) {
        let mut old = node.take();
        let size = old.as_object_mut().unwrap().remove("size");
        *node = json!({"id":container,"type":axis,"children":[old,new]});
        if let Some(size) = size {
            node["size"] = size;
        }
        // A stack active reference names the old child. Since its identity now
        // sits inside a wrapper, update that reference in the caller below.
        return true;
    }
    let active = node
        .get("active")
        .and_then(Value::as_str)
        .map(str::to_owned);
    if let Some(children) = node.get_mut("children").and_then(Value::as_array_mut) {
        for child in children {
            let direct = child["id"] == target;
            if split(child, target, axis, new, container) {
                if direct && active.as_deref() == Some(target) {
                    node["active"] = container.into();
                }
                return true;
            }
        }
    }
    false
}

/// What a close removed: local terminal references and which containers went too.
#[derive(Debug, Default, PartialEq)]
struct Closed {
    terminals: Vec<String>,
    tab: bool,
    space: bool,
}
fn find_node<'a>(node: &'a Value, id: &str) -> Option<&'a Value> {
    if node["id"] == id {
        return Some(node);
    }
    node.get("children")
        .and_then(Value::as_array)?
        .iter()
        .find_map(|c| find_node(c, id))
}
fn any_pane(node: &Value) -> bool {
    splittable(node)
        || node
            .get("children")
            .and_then(Value::as_array)
            .is_some_and(|c| c.iter().any(any_pane))
}
fn collect_terminals(node: &Value, out: &mut Vec<String>) {
    if let Some(t) = node.pointer("/content/terminal").and_then(Value::as_str) {
        out.push(t.to_owned());
    }
    for c in node
        .get("children")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        collect_terminals(c, out);
    }
}
/// A pixel-sized slot has no share to hand back.
fn weight(node: &Value) -> Option<f64> {
    if node.pointer("/size/px").is_some_and(|v| !v.is_null()) {
        return None;
    }
    Some(
        node.pointer("/size/weight")
            .and_then(Value::as_f64)
            .unwrap_or(1.0),
    )
}
/// Desktop Node::remove geometry: the share returns to the neighbor it was
/// split from (the one before, else the next); a stack activates the child
/// that slides into the slot.
fn remove_node(node: &mut Value, id: &str) -> Option<Value> {
    let kind = node["type"].as_str().map(str::to_owned);
    let was_active = node["active"] == id;
    let children = node.get_mut("children").and_then(Value::as_array_mut)?;
    let Some(i) = children.iter().position(|c| c["id"] == id) else {
        return children.iter_mut().find_map(|c| remove_node(c, id));
    };
    let removed = children.remove(i);
    if matches!(kind.as_deref(), Some("row" | "column"))
        && let Some(gone) = weight(&removed)
        && let Some(n) = children.get_mut(i.saturating_sub(1))
        && let Some(w) = weight(n)
    {
        if n.get("size").is_none_or(Value::is_null) {
            n["size"] = json!({});
        }
        n["size"]["weight"] = json!(w + gone);
    }
    let next = children
        .get(i)
        .or(children.last())
        .map(|n| n["id"].clone())
        .unwrap_or(Value::Null);
    if kind.as_deref() == Some("stack") && was_active {
        node["active"] = next;
    }
    Some(removed)
}
/// Desktop collapse: emptied rows/columns vanish and single-child ones give
/// way to that child, which takes the slot size. Stack children keep identity.
fn collapse(node: &mut Value) {
    let in_stack = node["type"] == "stack";
    let Some(children) = node.get_mut("children").and_then(Value::as_array_mut) else {
        return;
    };
    for c in children.iter_mut() {
        collapse(c);
    }
    if in_stack {
        return;
    }
    let container = |n: &Value| matches!(n["type"].as_str(), Some("row" | "column"));
    let count = |n: &Value| n["children"].as_array().map_or(0, Vec::len);
    children.retain(|n| !(container(n) && count(n) == 0));
    for n in children.iter_mut() {
        if container(n) && count(n) == 1 {
            let size = n.get("size").cloned();
            let mut only = n["children"].as_array_mut().unwrap().remove(0);
            match size {
                Some(size) => only["size"] = size,
                None => {
                    only.as_object_mut().unwrap().remove("size");
                }
            }
            *n = only;
        }
    }
}
/// Desktop close semantics: the last pane takes its tab, the last tab its space.
fn close_apply(doc: &mut Value, r: &Request) -> Result<Closed, ApiError> {
    let ss = doc
        .get_mut("spaces")
        .and_then(Value::as_array_mut)
        .ok_or_else(|| bad("Space not found on this machine"))?;
    let si = ss
        .iter()
        .position(|s| s["id"].as_str() == r.space.as_deref())
        .ok_or_else(|| bad("Space not found on this machine"))?;
    let mut closed = Closed::default();
    if r.action != "close-space" {
        let tabs = ss[si]
            .get_mut("tabs")
            .and_then(Value::as_array_mut)
            .ok_or_else(|| bad("Tab not found in requested space"))?;
        let ti = tabs
            .iter()
            .position(|t| t["id"].as_str() == r.tab.as_deref())
            .ok_or_else(|| bad("Tab not found in requested space"))?;
        let mut close_tab = r.action == "close-tab";
        if r.action == "close-pane" {
            let id = r.pane.as_deref().unwrap();
            let missing = || bad("Pane not found in requested tab");
            let root = tabs[ti].get_mut("root").ok_or_else(missing)?;
            let target = find_node(root, id).ok_or_else(missing)?;
            if !splittable(target) {
                return Err(bad("Only terminal or module panes can be closed"));
            }
            if target["closable"] == false {
                return Err(unsupported("This pane is marked as not closable"));
            }
            if root["id"] == id {
                close_tab = true;
            } else {
                let removed = remove_node(root, id).ok_or_else(missing)?;
                collapse(root);
                collect_terminals(&removed, &mut closed.terminals);
                close_tab = !any_pane(root);
            }
        }
        if close_tab {
            let removed = tabs.remove(ti);
            collect_terminals(&removed["root"], &mut closed.terminals);
            closed.tab = true;
        }
        if !(closed.tab && tabs.is_empty()) {
            return Ok(closed);
        }
    }
    let removed = ss.remove(si);
    for tab in removed["tabs"].as_array().into_iter().flatten() {
        collect_terminals(&tab["root"], &mut closed.terminals);
    }
    closed.tab = true;
    closed.space = true;
    Ok(closed)
}
/// Closing ends the whole tree: Core keeps a sub-agent running when its parent
/// dies. Kept sub-agents (given a tab of their own) are the person's: spared.
fn doomed(live: &Value, mut addresses: Vec<String>) -> Vec<String> {
    let mut i = 0;
    while i < addresses.len() {
        for t in live.as_array().into_iter().flatten() {
            let kept = t
                .pointer("/labels/herdr.space")
                .and_then(Value::as_str)
                .is_some_and(|s| !s.is_empty());
            if t["parent"].as_str() == Some(addresses[i].as_str())
                && !kept
                && let Some(a) = t["address"].as_str()
                && !addresses.iter().any(|d| d == a)
            {
                addresses.push(a.to_owned());
            }
        }
        i += 1;
    }
    addresses
}
fn error_kind(e: &anyhow::Error) -> Option<String> {
    serde_json::from_str::<Value>(&e.to_string())
        .ok()?
        .pointer("/data/kind")?
        .as_str()
        .map(str::to_owned)
}
/// End every program `closed` takes out of the layout (and its unkept
/// sub-agents) that this request has not ended yet.
async fn end(
    app: &Shared,
    body: &Request,
    closed: &Closed,
    ended: &mut Vec<String>,
) -> Result<(), ApiError> {
    let live = app.core.state.borrow()["terminals"].clone();
    let terminals = doomed(
        &live,
        closed
            .terminals
            .iter()
            .map(|t| match &body.on {
                Some(machine) => format!("{machine}/{t}"),
                None => t.clone(),
            })
            .collect(),
    );
    for address in terminals {
        if ended.contains(&address) {
            continue;
        }
        if let Err(e) = app
            .core
            .call("terminal.kill", json!({"terminal":address}))
            .await
            && error_kind(&e).as_deref() != Some("not_found")
        {
            return Err(error(
                StatusCode::BAD_GATEWAY,
                format!(
                    "Could not end terminal {address} ({} already ended); the layout was not changed. Refresh before retrying: {e}",
                    ended.len()
                ),
            ));
        }
        ended.push(address);
    }
    Ok(())
}
/// Programs end first, then the layout. A live labeled terminal without a pane
/// would be adopted back by a running desktop (recreating a closed space); a
/// pane whose program has ended is something the desktop also removes itself,
/// so a conflicting write is re-planned against the newer document instead of
/// failing after the irreversible step.
async fn close(app: &Shared, body: &Request, mut doc: Value) -> Result<Json<Value>, ApiError> {
    // Missing targets and non-closable panes fail before anything is ended.
    let mut closed = close_apply(&mut doc, body)?;
    validate_document(&doc)?;
    let mut terminals = Vec::new();
    end(app, body, &closed, &mut terminals).await?;
    let mut version = body.version;
    for _ in 0..4 {
        match app
            .core
            .call(
                "doc.set",
                json!({"name":"herdr-app","on":body.on,"version":version,"value":doc}),
            )
            .await
        {
            Ok(written) => {
                let version = written["version"].as_u64().ok_or_else(|| {
                    error(
                        StatusCode::BAD_GATEWAY,
                        "doc.set returned no version; the terminals ended but the layout write outcome is unknown. Refresh before retrying",
                    )
                })?;
                return Ok(Json(
                    json!({"on":body.on,"version":version,"value":doc,"closed":{"tab":closed.tab,"space":closed.space},"ended":terminals}),
                ));
            }
            Err(e) => {
                let ApiError(status, message) = rpc_error(e);
                if status != StatusCode::CONFLICT {
                    return Err(error(
                        status,
                        format!(
                            "The terminals ended, but the layout was not updated: {message}. Refresh before retrying"
                        ),
                    ));
                }
            }
        }
        let read = app
            .core
            .call("doc.get", json!({"name":"herdr-app","on":body.on}))
            .await
            .map_err(rpc_error)?;
        version = read["version"]
            .as_u64()
            .ok_or_else(|| unsupported("doc.get returned no valid version"))?;
        doc = if read["value"].is_null() {
            json!({"spaces":[]})
        } else {
            read["value"].clone()
        };
        validate_document(&doc)?;
        // Another client already removed the ended pane: nothing left to write.
        let Ok(replanned) = close_apply(&mut doc, body) else {
            return Ok(Json(
                json!({"on":body.on,"version":version,"value":doc,"closed":{"tab":closed.tab,"space":closed.space},"ended":terminals}),
            ));
        };
        validate_document(&doc)?;
        // The newer tab or space may hold a pane another client added since the
        // first plan. This write removes it too, so its program ends first: the
        // first plan's list alone would leave it running, labeled and paneless.
        end(app, body, &replanned, &mut terminals).await?;
        closed = replanned;
    }
    Err(error(
        StatusCode::CONFLICT,
        "The terminals ended, but the layout kept changing elsewhere. Refresh before retrying",
    ))
}

// Current desktop documents are unversioned. Preserve arbitrary extension
// fields, but never silently edit an explicitly versioned/new structural kind.
fn schema(v: &Value) -> Result<(), ApiError> {
    if ["schema", "$schema", "schema_version", "schemaVersion"]
        .iter()
        .any(|k| v.get(k).is_some())
    {
        return Err(unsupported(
            "Explicit layout schema is unsupported; current herdr-app documents are unversioned",
        ));
    }
    Ok(())
}
fn object(v: &Value) -> Result<(), ApiError> {
    if v.is_object() {
        Ok(())
    } else {
        Err(unsupported("Layout object expected"))
    }
}
fn optional_string(v: &Value, key: &str) -> Result<(), ApiError> {
    if v.get(key).is_some_and(|v| !v.is_string()) {
        return Err(unsupported(format!("Invalid layout {key}")));
    }
    Ok(())
}
fn identity(v: &Value, ids: &mut HashSet<String>) -> Result<(), ApiError> {
    let id = v["id"]
        .as_str()
        .filter(|id| valid_id(id))
        .ok_or_else(|| unsupported("Invalid/missing machine-local layout ID"))?;
    if !ids.insert(id.to_owned()) {
        return Err(unsupported(format!("Duplicate layout ID {id}")));
    }
    Ok(())
}
fn validate_document(doc: &Value) -> Result<(), ApiError> {
    object(doc)?;
    schema(doc)?;
    let mut spaces_ids = HashSet::new();
    let mut tabs_ids = HashSet::new();
    let mut nodes_ids = HashSet::new();
    if let Some(ss) = doc.get("spaces") {
        for s in ss
            .as_array()
            .ok_or_else(|| unsupported("spaces must be an array"))?
        {
            object(s)?;
            schema(s)?;
            identity(s, &mut spaces_ids)?;
            optional_string(s, "name")?;
            optional_string(s, "folder")?;
            if let Some(tabs) = s.get("tabs") {
                for tab in tabs
                    .as_array()
                    .ok_or_else(|| unsupported("tabs must be an array"))?
                {
                    object(tab)?;
                    schema(tab)?;
                    identity(tab, &mut tabs_ids)?;
                    optional_string(tab, "name")?;
                    if let Some(root) = tab.get("root") {
                        validate_node(root, &mut nodes_ids, 0)?;
                    }
                }
            }
        }
    }
    Ok(())
}
fn positive(v: &Value) -> bool {
    v.as_f64().is_some_and(|n| n.is_finite() && n > 0.0)
}
fn validate_content(v: &Value) -> Result<(), ApiError> {
    object(v)?;
    let variants = ["terminal", "mod", "tab", "context", "agent"];
    let keys: Vec<_> = variants.iter().filter(|k| v.get(**k).is_some()).collect();
    if keys.len() != 1 {
        return Err(unsupported("Unknown or ambiguous layout content"));
    }
    let key = *keys[0];
    let name = v[key]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| unsupported("Invalid layout content reference"))?;
    if key == "terminal" && !valid_id(name) {
        return Err(unsupported("Terminal reference must be machine-local"));
    }
    if let Some(frame) = v.get("pane").filter(|x| !x.is_null()) {
        validate_style(frame)?;
    }
    Ok(())
}
/// Validate known rendering fields too, without serializing them or interpreting
/// extension fields. An invalid authored style must not be written back as if
/// this client understood the document.
fn validate_style(v: &Value) -> Result<(), ApiError> {
    object(v)?;
    for key in [
        "font",
        "ui_font",
        "shadow",
        "preview",
        "terminal_menu",
        "toast",
        "title",
        "reveal",
        "position",
    ] {
        if v.get(key).is_some_and(|x| !x.is_null()) {
            optional_string(v, key)?;
        }
    }
    for key in [
        "radius",
        "gap",
        "height",
        "font_size",
        "terminal_line_height",
        "terminal_scroll_speed",
        "terminal_opacity",
    ] {
        if v.get(key)
            .is_some_and(|x| !x.is_null() && !x.as_f64().is_some_and(|n| n.is_finite() && n >= 0.0))
        {
            return Err(unsupported(format!("Invalid style {key}")));
        }
    }
    if v.get("lone").is_some_and(|x| !x.is_boolean()) {
        return Err(unsupported("Invalid pane lone flag"));
    }
    if let Some(theme) = v.get("theme").filter(|x| !x.is_null())
        && !theme.is_string()
    {
        object(theme)?;
        if !theme["light"].is_string() || !theme["dark"].is_string() {
            return Err(unsupported("Invalid theme choice"));
        }
    }
    if let Some(colors) = v.get("colors").filter(|x| !x.is_null()) {
        object(colors)?;
        if colors.as_object().unwrap().values().any(|c| !c.is_string()) {
            return Err(unsupported("Invalid theme colors"));
        }
    }
    for key in ["terminal_padding", "traffic_lights"] {
        if let Some(x) = v.get(key).filter(|x| !x.is_null()) {
            validate_pair(x)?;
        }
    }
    if let Some(x) = v.get("padding").filter(|x| !x.is_null())
        && !x.is_number()
    {
        validate_pair(x)?;
    }
    if let Some(x) = v.get("titlebar").filter(|x| !x.is_null())
        && !matches!(x.as_str(), Some("system" | "none"))
    {
        return Err(unsupported("Unsupported titlebar"));
    }
    for key in ["border", "divider", "focus"] {
        if let Some(line) = v.get(key).filter(|x| !x.is_null()) {
            object(line)?;
            if key == "focus" && (line.get("border").is_some() || line.get("background").is_some())
            {
                if line
                    .get("background")
                    .is_some_and(|x| !x.is_null() && !x.is_string())
                {
                    return Err(unsupported("Invalid focus background"));
                }
                if let Some(border) = line.get("border").filter(|x| !x.is_null()) {
                    validate_line(border)?;
                }
            } else {
                validate_line(line)?;
            }
        }
    }
    if let Some(bg) = v.get("background").filter(|x| !x.is_null())
        && !bg.is_string()
    {
        object(bg)?;
        if let Some(g) = bg.get("gradient") {
            if !g
                .as_array()
                .is_some_and(|a| a.len() == 2 && a.iter().all(Value::is_string))
                || bg.get("angle").is_some_and(|a| !a.is_number())
            {
                return Err(unsupported("Invalid gradient"));
            }
        } else if bg["image"].is_string() {
            if bg
                .get("fit")
                .is_some_and(|x| !matches!(x.as_str(), Some("cover" | "contain")))
            {
                return Err(unsupported("Unsupported image fit"));
            }
        } else {
            return Err(unsupported("Unsupported background"));
        }
    }
    if let Some(c) = v.get("cloned_from").filter(|x| !x.is_null()) {
        object(c)?;
        if !c["name"].is_string() || !c["version"].is_string() {
            return Err(unsupported("Invalid cloned_from"));
        }
    }
    if let Some(header) = v.get("header").filter(|x| !x.is_null()) {
        validate_style(header)?;
        let c = &header["content"];
        if !c.is_string() && !c.get("mod").is_some_and(Value::is_string) {
            return Err(unsupported("Unsupported header content"));
        }
    }
    Ok(())
}
fn validate_line(v: &Value) -> Result<(), ApiError> {
    object(v)?;
    if v.get("width")
        .is_some_and(|x| !x.as_f64().is_some_and(|n| n >= 0.0))
        || v.get("color").is_some_and(|x| !x.is_string())
    {
        return Err(unsupported("Invalid layout line"));
    }
    Ok(())
}
fn validate_pair(v: &Value) -> Result<(), ApiError> {
    if !v
        .as_array()
        .is_some_and(|a| a.len() == 2 && a.iter().all(Value::is_number))
    {
        return Err(unsupported("Expected numeric pair"));
    }
    Ok(())
}
fn validate_node(v: &Value, ids: &mut HashSet<String>, depth: usize) -> Result<(), ApiError> {
    if depth > 64 {
        return Err(unsupported("Layout is too deep"));
    }
    object(v)?;
    schema(v)?;
    identity(v, ids)?;
    validate_style(v)?;
    for key in [
        "title",
        "font",
        "ui_font",
        "shadow",
        "preview",
        "terminal_menu",
        "toast",
    ] {
        if v.get(key).is_some_and(|x| !x.is_null()) {
            optional_string(v, key)?;
        }
    }
    for key in ["hidden", "window_drag", "movable", "closable", "resizable"] {
        if v.get(key).is_some_and(|x| {
            !(x.is_boolean() || x.is_null() && matches!(key, "movable" | "closable" | "resizable"))
        }) {
            return Err(unsupported(format!("Invalid layout {key}")));
        }
    }
    if let Some(size) = v.get("size").filter(|x| !x.is_null()) {
        object(size)?;
        let px = size.get("px");
        let weight = size.get("weight");
        if px.is_some() == weight.is_some() || !px.or(weight).is_some_and(positive) {
            return Err(unsupported("Invalid layout size"));
        }
    }
    for key in [
        "min",
        "max",
        "radius",
        "gap",
        "font_size",
        "terminal_line_height",
        "terminal_scroll_speed",
        "terminal_opacity",
    ] {
        if v.get(key)
            .is_some_and(|x| !x.is_null() && !x.as_f64().is_some_and(|n| n.is_finite() && n >= 0.0))
        {
            return Err(unsupported(format!("Invalid layout {key}")));
        }
    }
    if let (Some(min), Some(max)) = (v["min"].as_f64(), v["max"].as_f64())
        && min > max
    {
        return Err(unsupported("Layout min exceeds max"));
    }
    match v["type"].as_str() {
        Some("block") => {
            if v.get("children").is_some() {
                return Err(unsupported("Block cannot have children"));
            }
            validate_content(&v["content"])?;
        }
        Some("row" | "column" | "stack") => {
            if v.get("content").is_some() {
                return Err(unsupported("Container cannot have block content"));
            }
            let children = v["children"]
                .as_array()
                .ok_or_else(|| unsupported("Container children must be an array"))?;
            for c in children {
                validate_node(c, ids, depth + 1)?;
            }
            if let Some(active) = v.get("active").filter(|x| !x.is_null())
                && (v["type"] != "stack"
                    || !active.is_string()
                    || !children.iter().any(|c| c["id"] == *active))
            {
                return Err(unsupported("Invalid stack active child reference"));
            }
        }
        _ => return Err(unsupported("Unsupported future layout node type")),
    }
    if let Some(floats) = v.get("floating") {
        for f in floats
            .as_array()
            .ok_or_else(|| unsupported("floating must be an array"))?
        {
            object(f)?;
            identity(f, ids)?;
            validate_content(&f["content"])?;
            if f.get("edge")
                .is_some_and(|e| !matches!(e.as_str(), Some("top" | "right" | "bottom" | "left")))
                || f.get("align")
                    .is_some_and(|e| !matches!(e.as_str(), Some("start" | "center" | "end")))
            {
                return Err(unsupported("Invalid floating geometry"));
            }
            if f.get("hidden").is_some_and(|x| !x.is_boolean())
                || f.get("peek").is_some_and(|x| !x.is_null() && !positive(x))
            {
                return Err(unsupported("Invalid floating visibility/peek"));
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    fn doc() -> Value {
        json!({"extension":{"retain":[1,2]},"spaces":[{"id":"s","name":"old","folder":"/w","color":"teal","tabs":[{"id":"t","name":"old tab","future":42,"root":{"id":"t","type":"row","extra":"root","children":[{"id":"p","type":"block","size":{"weight":0.6,"extra":true},"unknown":[1],"content":{"terminal":"t1","extra":"keep"}},{"id":"q","type":"block","content":{"mod":"viewer","props":{"a":1}}}]}}]}]})
    }
    fn request(action: &str) -> Request {
        serde_json::from_value(json!({"action":action,"on":null,"space":"s","tab":"t","pane":"p","name":"renamed","version":4})).unwrap()
    }
    fn close_request(action: &str, pane: &str) -> Request {
        serde_json::from_value(
            json!({"action":action,"on":null,"space":"s","tab":"t","pane":pane,"version":4}),
        )
        .unwrap()
    }
    #[test]
    fn close_pane_returns_its_share_and_collapses_like_desktop() {
        let mut d = doc();
        // p(0.6) | column[ a , stack[b*, c] ]
        d["spaces"][0]["tabs"][0]["root"]["children"][1] = json!({"id":"col","type":"column","size":{"weight":0.4},"children":[
            {"id":"a","type":"block","content":{"terminal":"t2"}},
            {"id":"st","type":"stack","active":"b","children":[
                {"id":"b","type":"block","content":{"terminal":"t3"}},
                {"id":"c","type":"block","content":{"terminal":"t4"}}]}]});
        validate_document(&d).unwrap();
        let r = close_request("close-pane", "b");
        r.validate().unwrap();
        let closed = close_apply(&mut d, &r).unwrap();
        assert_eq!(
            closed,
            Closed {
                terminals: vec!["t3".into()],
                tab: false,
                space: false
            }
        );
        validate_document(&d).unwrap();
        assert_eq!(
            d["spaces"][0]["tabs"][0]["root"]["children"][1]["children"][1]["active"],
            "c"
        );
        // Removing `a` leaves a one-child column: the stack takes its slot and size.
        let closed = close_apply(&mut d, &close_request("close-pane", "a")).unwrap();
        assert_eq!(closed.terminals, ["t2"]);
        validate_document(&d).unwrap();
        let root = &d["spaces"][0]["tabs"][0]["root"];
        assert_eq!(root["extra"], "root");
        assert_eq!(root["children"][1]["id"], "st");
        assert_eq!(root["children"][1]["size"], json!({"weight":0.4}));
        // The share goes to the neighbor before it; unknown size fields survive.
        close_apply(&mut d, &close_request("close-pane", "st")).unwrap_err();
        let closed = close_apply(&mut d, &close_request("close-pane", "c")).unwrap();
        assert_eq!(closed.terminals, ["t4"]);
        let mut d2 = doc();
        close_apply(&mut d2, &close_request("close-pane", "q")).unwrap();
        let p = &d2["spaces"][0]["tabs"][0]["root"]["children"][0];
        assert_eq!(p["size"], json!({"weight":1.6,"extra":true}));
        assert_eq!(p["content"]["extra"], "keep");
        assert_eq!(d2["extension"], doc()["extension"]);
    }
    #[test]
    fn closing_the_last_pane_closes_tab_then_space() {
        let mut d = doc();
        d["spaces"][0]["tabs"].as_array_mut().unwrap().push(json!({"id":"u","root":{"id":"u","type":"row","children":[{"id":"z","type":"block","content":{"terminal":"t7"}}]}}));
        let mut r = close_request("close-pane", "z");
        r.tab = Some("u".into());
        assert_eq!(
            close_apply(&mut d, &r).unwrap(),
            Closed {
                terminals: vec!["t7".into()],
                tab: true,
                space: false
            }
        );
        assert_eq!(d["spaces"][0]["tabs"].as_array().unwrap().len(), 1);
        close_apply(&mut d, &close_request("close-pane", "q")).unwrap();
        // `p` is now the only pane: closing it removes the tab and the space.
        let closed = close_apply(&mut d, &close_request("close-pane", "p")).unwrap();
        assert_eq!(
            closed,
            Closed {
                terminals: vec!["t1".into()],
                tab: true,
                space: true
            }
        );
        assert_eq!(d["spaces"], json!([]));
        assert_eq!(d["extension"], doc()["extension"]);
        validate_document(&d).unwrap();
    }
    #[test]
    fn close_tab_and_space_collect_every_terminal_and_reject_bad_targets() {
        let mut d = doc();
        let closed = close_apply(&mut d, &close_request("close-tab", "p")).unwrap();
        assert_eq!(
            closed,
            Closed {
                terminals: vec!["t1".into()],
                tab: true,
                space: true
            }
        );
        let mut d = doc();
        let mut r = close_request("close-space", "p");
        r.tab = None;
        r.pane = None;
        r.validate().unwrap();
        assert_eq!(close_apply(&mut d, &r).unwrap().terminals, ["t1"]);
        assert_eq!(d["spaces"], json!([]));
        let mut d = doc();
        let before = d.clone();
        close_apply(&mut d, &close_request("close-pane", "missing")).unwrap_err();
        close_apply(&mut d, &close_request("close-pane", "t")).unwrap_err();
        d["spaces"][0]["tabs"][0]["root"]["children"][0]["closable"] = false.into();
        let before_locked = d.clone();
        assert_eq!(
            close_apply(&mut d, &close_request("close-pane", "p"))
                .unwrap_err()
                .0,
            StatusCode::UNPROCESSABLE_ENTITY
        );
        assert_eq!(d, before_locked);
        assert_ne!(d, before);
        let mut named = close_request("close-tab", "p");
        named.name = Some("x".into());
        named.validate().unwrap_err();
        let mut no_pane = close_request("close-pane", "p");
        no_pane.pane = None;
        no_pane.validate().unwrap_err();
    }
    #[test]
    fn doomed_includes_unkept_sub_agents_all_the_way_down() {
        let live = json!([
            {"address":"t1"},
            {"address":"t2","parent":"t1"},
            {"address":"t3","parent":"t2","labels":{"herdr.space":""}},
            {"address":"t4","parent":"t1","labels":{"herdr.space":"s"}},
            {"address":"t5","parent":"t4"},
            {"address":"t6","parent":"t9"}
        ]);
        assert_eq!(doomed(&live, vec!["t1".into()]), ["t1", "t2", "t3"]);
    }
    #[test]
    fn new_pane_appends_to_requested_tab_without_changing_existing_nodes() {
        for axis in ["row", "column"] {
            let mut d = doc();
            d["spaces"][0]["tabs"][0]["root"]["type"] = axis.into();
            let before = d.clone();
            let mut r = request("new-pane");
            r.pane = None;
            r.validate().unwrap();
            let p = Plan::new(&r);
            assert!(p.creates_terminal);
            apply(&mut d, &r, &p, "t9").unwrap();
            validate_document(&d).unwrap();
            assert_eq!(d["extension"], before["extension"]);
            let children = d["spaces"][0]["tabs"][0]["root"]["children"]
                .as_array()
                .unwrap();
            assert_eq!(children.len(), 3);
            assert_eq!(
                children[0],
                before["spaces"][0]["tabs"][0]["root"]["children"][0]
            );
            assert_eq!(
                children[1],
                before["spaces"][0]["tabs"][0]["root"]["children"][1]
            );
            assert_eq!(children[2]["content"]["terminal"], "t9");
        }
    }
    #[test]
    fn new_pane_handles_empty_tabs_and_preserves_stack_roots() {
        let mut d = doc();
        d["spaces"][0]["tabs"][0]["root"]["children"] = json!([]);
        let r = request("new-pane");
        let p = Plan::new(&r);
        apply(&mut d, &r, &p, "t9").unwrap();
        validate_document(&d).unwrap();
        assert_eq!(
            d["spaces"][0]["tabs"][0]["root"]["children"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
        let mut d = doc();
        let root = &mut d["spaces"][0]["tabs"][0]["root"];
        root["type"] = "stack".into();
        root["active"] = "q".into();
        root["size"] = json!({"px":200});
        let before = root.clone();
        apply(&mut d, &r, &p, "t9").unwrap();
        validate_document(&d).unwrap();
        let root = &d["spaces"][0]["tabs"][0]["root"];
        assert_eq!(root["type"], "row");
        assert_eq!(root["size"], before["size"]);
        assert_eq!(root["children"][0]["active"], "q");
        assert_eq!(root["children"][0]["children"], before["children"]);
        assert_eq!(root["children"][0]["extra"], before["extra"]);
        assert_eq!(root["children"][1]["content"]["terminal"], "t9");
        let mut missing_tab = request("new-pane");
        missing_tab.tab = None;
        assert!(missing_tab.validate().is_err());
    }
    #[test]
    fn creation_appends_without_changing_existing_layout_or_view() {
        for action in ["new-space", "new-tab"] {
            let mut d = doc();
            let before = d.clone();
            let r = request(action);
            let p = Plan::new(&r);
            apply(&mut d, &r, &p, "t9").unwrap();
            validate_document(&d).unwrap();
            assert_eq!(d["extension"], before["extension"]);
            let added = if action == "new-space" {
                assert_eq!(d["spaces"][0], before["spaces"][0]);
                assert_eq!(d["spaces"][1]["name"], "renamed");
                &d["spaces"][1]["tabs"][0]
            } else {
                assert_eq!(d["spaces"][0]["tabs"][0], before["spaces"][0]["tabs"][0]);
                assert_eq!(d["spaces"][0]["tabs"][1]["name"], "renamed");
                &d["spaces"][0]["tabs"][1]
            };
            assert_eq!(added["root"]["children"][0]["content"]["terminal"], "t9");
            assert!(added.get("focused").is_none());
            assert!(d.get("active").is_none());
        }
        assert_eq!(local_terminal("remote/t9", Some("remote")).unwrap(), "t9");
        assert!(local_terminal("other/t9", Some("remote")).is_err());
    }
    #[test]
    fn rename_preserves_every_other_field() {
        for (action, path) in [
            ("rename-space", "/spaces/0/name"),
            ("rename-tab", "/spaces/0/tabs/0/name"),
        ] {
            let mut d = doc();
            let mut expected = d.clone();
            *expected.pointer_mut(path).unwrap() = json!("renamed");
            let r = request(action);
            apply(&mut d, &r, &Plan::new(&r), "unused").unwrap();
            validate_document(&d).unwrap();
            assert_eq!(d, expected);
        }
    }
    #[test]
    fn split_same_axis_halves_share_and_preserves_extensions() {
        let mut d = doc();
        let r = request("split");
        let p = Plan::new(&r);
        apply(&mut d, &r, &p, "t2").unwrap();
        validate_document(&d).unwrap();
        let c = &d["spaces"][0]["tabs"][0]["root"]["children"];
        assert_eq!(c[0]["size"], json!({"weight":0.3,"extra":true}));
        assert_eq!(c[1]["size"]["weight"], 0.3);
        assert_eq!(c[2]["id"], "q");
        assert_eq!(
            c[0]["content"],
            doc()["spaces"][0]["tabs"][0]["root"]["children"][0]["content"]
        );
        assert_eq!(d["extension"], doc()["extension"]);
    }
    #[test]
    fn split_wrap_moves_size_and_updates_stack_reference() {
        let mut n = json!({"id":"stack","type":"stack","active":"p","children":[{"id":"p","type":"block","size":{"px":200},"extra":1,"content":{"terminal":"t1"}}]});
        assert!(split(
            &mut n,
            "p",
            "column",
            &json!({"id":"new","type":"block","content":{"terminal":"t2"}}),
            "wrap"
        ));
        assert_eq!(n["active"], "wrap");
        assert_eq!(n["children"][0]["size"]["px"], 200);
        assert!(n["children"][0]["children"][0].get("size").is_none());
        assert_eq!(n["children"][0]["children"][0]["extra"], 1);
        validate_node(&n, &mut HashSet::new(), 0).unwrap();
    }
    #[test]
    fn invalid_layout_and_future_schema_refused() {
        for path in [
            "/spaces/0/tabs/0/root/type",
            "/spaces/0/tabs/0/root/children/1/id",
        ] {
            let mut d = doc();
            *d.pointer_mut(path).unwrap() = json!(if path.ends_with("type") {
                "future-kind"
            } else {
                "p"
            });
            assert!(validate_document(&d).is_err());
        }
        let mut d = doc();
        d["schema_version"] = json!(2);
        assert!(validate_document(&d).is_err());
        let mut n = json!({"id":"s","type":"stack","active":"missing","children":[]});
        assert!(validate_node(&n, &mut HashSet::new(), 0).is_err());
        n["active"] = Value::Null;
        assert!(validate_node(&n, &mut HashSet::new(), 0).is_ok());
    }
    #[test]
    fn versions_are_strict() {
        assert!(check_version(&json!({"value":null,"version":4}), 4).is_ok());
        assert_eq!(
            check_version(&json!({"value":null,"version":5}), 4)
                .unwrap_err()
                .0,
            StatusCode::CONFLICT
        );
        assert!(check_version(&json!({"value":null}), 0).is_err());
        assert_eq!(
            rpc_error(anyhow::anyhow!("{}", json!({"data":{"kind":"conflict"}}))).0,
            StatusCode::CONFLICT
        );
    }
    #[tokio::test]
    async fn close_ends_the_program_first_and_accepts_a_concurrent_removal() {
        use tokio::{
            io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
            net::UnixListener,
        };
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("core.sock");
        let listener = UnixListener::bind(&path).unwrap();
        let server = tokio::spawn(async move {
            let mut removed = doc();
            close_apply(&mut removed, &close_request("close-pane", "p")).unwrap();
            // Core drops the connection on RPC errors: the re-read reconnects.
            for methods in [
                &["hello", "doc.get", "terminal.kill", "doc.set"][..],
                &["hello", "doc.get"][..],
            ] {
                let (io, _) = listener.accept().await.unwrap();
                let mut io = BufReader::new(io);
                for method in methods {
                    let mut line = String::new();
                    io.read_line(&mut line).await.unwrap();
                    let req: Value = serde_json::from_str(&line).unwrap();
                    assert_eq!(req["method"], *method);
                    let response = match *method {
                        "hello" => json!({"id":req["id"],"result":{"generation":1}}),
                        "doc.get" if methods.len() == 4 => {
                            json!({"id":req["id"],"result":{"version":4,"value":doc()}})
                        }
                        "doc.get" => {
                            json!({"id":req["id"],"result":{"version":5,"value":removed}})
                        }
                        "terminal.kill" => {
                            assert_eq!(req["params"]["terminal"], "t1");
                            json!({"id":req["id"],"result":{"address":"t1","reason":"killed"}})
                        }
                        _ => {
                            assert_eq!(req["params"]["version"], 4);
                            assert_eq!(req["params"]["value"], removed);
                            json!({"id":req["id"],"error":{"data":{"kind":"conflict"},"message":"changed"}})
                        }
                    };
                    io.get_mut()
                        .write_all(format!("{response}\n").as_bytes())
                        .await
                        .unwrap();
                }
                if methods.len() == 2 {
                    let mut line = String::new();
                    match tokio::time::timeout(
                        std::time::Duration::from_millis(100),
                        io.read_line(&mut line),
                    )
                    .await
                    {
                        Err(_) | Ok(Ok(0)) => {}
                        other => panic!("nothing left to write or end: {other:?} {line}"),
                    }
                }
            }
        });
        let app = std::sync::Arc::new(crate::App {
            updates: crate::update::Updater::development(),
            core: crate::core::Core::new(path),
            auth: crate::auth::Auth::new("a".repeat(64), None),
        });
        let mut headers = HeaderMap::new();
        headers.insert(
            "authorization",
            format!("Bearer {}", "a".repeat(64)).parse().unwrap(),
        );
        let Json(reply) = handle(State(app), headers, Json(close_request("close-pane", "p")))
            .await
            .unwrap();
        assert_eq!(reply["version"], 5);
        assert_eq!(reply["ended"], json!(["t1"]));
        assert_eq!(reply["closed"], json!({"tab":false,"space":false}));
        server.await.unwrap();
    }
    #[test]
    fn new_terminals_follow_the_target_not_the_viewer() {
        let mut d = doc();
        d["spaces"][0]["tabs"].as_array_mut().unwrap().push(
            json!({"id":"u","name":"","root":{"id":"u","type":"row","children":[
            {"id":"a","type":"block","content":{"terminal":"t2"}},
            {"id":"b","type":"block","content":{"terminal":"t3"}}]}}),
        );
        let follow = |action: &str, tab: &str, pane: Option<&str>| {
            let r: Request = serde_json::from_value(
                json!({"action":action,"on":null,"space":"s","tab":tab,"pane":pane,"version":4}),
            )
            .unwrap();
            follow_terminal(&d, &r)
        };
        // The pane being split, or the viewer's focused pane in the target tab.
        assert_eq!(follow("split", "u", Some("b")).as_deref(), Some("t3"));
        assert_eq!(follow("new-pane", "u", Some("b")).as_deref(), Some("t3"));
        // A pane from another tab, a mod pane or no pane: the tab's first terminal.
        assert_eq!(follow("new-pane", "u", Some("p")).as_deref(), Some("t2"));
        assert_eq!(follow("new-pane", "t", Some("q")).as_deref(), Some("t1"));
        assert_eq!(follow("new-pane", "u", None).as_deref(), Some("t2"));
        // A new tab may follow any pane of its space, else the space's first terminal.
        assert_eq!(follow("new-tab", "u", Some("b")).as_deref(), Some("t3"));
        assert_eq!(follow("new-tab", "t", None).as_deref(), Some("t1"));
        assert_eq!(follow("new-space", "t", Some("b")), None);
        assert_eq!(follow("rename-tab", "t", Some("b")), None);
    }
    /// A scripted Core: one list of (method, reply) per expected connection, in
    /// order. `reply` gets the request and returns `{"result":..}` or `{"error":..}`.
    /// Anything beyond the script fails the test.
    type Step = (&'static str, Box<dyn Fn(&Value) -> Value + Send>);
    fn step(method: &'static str, reply: impl Fn(&Value) -> Value + Send + 'static) -> Step {
        (method, Box::new(reply))
    }
    fn conflict() -> Value {
        json!({"error":{"data":{"kind":"conflict"},"message":"changed"}})
    }
    fn scripted_core(
        script: Vec<Vec<Step>>,
    ) -> (
        tempfile::TempDir,
        Shared,
        HeaderMap,
        tokio::task::JoinHandle<()>,
    ) {
        use tokio::{
            io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
            net::UnixListener,
        };
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("core.sock");
        let listener = UnixListener::bind(&path).unwrap();
        let server = tokio::spawn(async move {
            let mut last = None;
            for steps in script {
                let (io, _) = listener.accept().await.unwrap();
                let mut io = BufReader::new(io);
                for (method, reply) in
                    std::iter::once(step("hello", |_| json!({"result":{"generation":1}})))
                        .chain(steps)
                {
                    let mut line = String::new();
                    io.read_line(&mut line).await.unwrap();
                    let req: Value = serde_json::from_str(&line).unwrap();
                    assert_eq!(req["method"], method, "{line}");
                    let mut response = reply(&req["params"]);
                    response["id"] = req["id"].clone();
                    io.get_mut()
                        .write_all(format!("{response}\n").as_bytes())
                        .await
                        .unwrap();
                }
                last = Some(io);
            }
            let mut line = String::new();
            match tokio::time::timeout(
                std::time::Duration::from_millis(100),
                last.as_mut().unwrap().read_line(&mut line),
            )
            .await
            {
                Err(_) | Ok(Ok(0)) => {}
                other => panic!("unexpected call after the script: {other:?} {line}"),
            }
            assert!(
                tokio::time::timeout(std::time::Duration::from_millis(50), listener.accept())
                    .await
                    .is_err(),
                "unexpected reconnect after the script"
            );
        });
        let app = std::sync::Arc::new(crate::App {
            updates: crate::update::Updater::development(),
            core: crate::core::Core::new(path),
            auth: crate::auth::Auth::new("a".repeat(64), None),
        });
        let mut headers = HeaderMap::new();
        headers.insert(
            "authorization",
            format!("Bearer {}", "a".repeat(64)).parse().unwrap(),
        );
        (dir, app, headers, server)
    }
    /// Up to the write of a new tab that follows pane `p` and got terminal `t2`.
    fn create_until_write(write: impl Fn(&Value) -> Value + Send + 'static) -> Vec<Step> {
        vec![
            step("doc.get", |_| json!({"result":{"version":4,"value":doc()}})),
            step("terminal.get", |p| {
                assert_eq!(p["terminal"], "t1");
                json!({"result":{"address":"t1","cwd":"/launch","foreground":{"cwd":"/live"}}})
            }),
            step("terminal.run", |p| {
                // Follows the named pane's live folder, not the space's.
                assert_eq!(p["cwd"], "/live");
                assert_eq!(p["keep"], true);
                assert_eq!(p["no_parent"], true);
                assert!(p.get("labels").is_none());
                json!({"result":{"address":"t2"}})
            }),
            step("doc.set", move |p| {
                assert_eq!(p["version"], 4);
                write(p)
            }),
        ]
    }
    #[tokio::test]
    async fn create_conflict_places_the_same_terminal_in_the_newer_document() {
        // The desktop app renamed the space while the shell was starting.
        let mut newer = doc();
        newer["spaces"][0]["name"] = "renamed elsewhere".into();
        let (_dir, app, headers, server) = scripted_core(vec![
            // Core drops the connection on RPC errors: the re-read reconnects.
            create_until_write(|_| conflict()),
            vec![
                step(
                    "doc.get",
                    move |_| json!({"result":{"version":5,"value":newer}}),
                ),
                step("doc.set", |p| {
                    assert_eq!(p["version"], 5);
                    let space = &p["value"]["spaces"][0];
                    assert_eq!(space["name"], "renamed elsewhere");
                    assert_eq!(
                        space["tabs"][1]["root"]["children"][0]["content"]["terminal"],
                        "t2"
                    );
                    json!({"result":{"version":6}})
                }),
                step("terminal.label", |p| {
                    assert_eq!(p["terminal"], "t2");
                    assert_eq!(p["labels"]["herdr.space"], "s");
                    json!({"result":{}})
                }),
            ],
        ]);
        let Json(reply) = handle(State(app), headers, Json(request("new-tab")))
            .await
            .unwrap();
        assert_eq!(reply["version"], 6);
        assert_eq!(reply["terminal"], "t2");
        assert_eq!(reply["value"]["spaces"][0]["name"], "renamed elsewhere");
        assert!(reply.get("warning").is_none());
        server.await.unwrap();
    }
    #[tokio::test]
    async fn create_conflict_that_cannot_be_placed_ends_the_new_terminal() {
        // Once because the space is gone, once because the layout never settles.
        for gone in [true, false] {
            let reread = move |version: u64| {
                vec![
                    step("doc.get", move |_| {
                        let value = if gone { json!({"spaces":[]}) } else { doc() };
                        json!({"result":{"version":version,"value":value}})
                    }),
                    if gone {
                        step("terminal.kill", |p| {
                            assert_eq!(p["terminal"], "t2");
                            json!({"result":{"address":"t2","reason":"killed"}})
                        })
                    } else {
                        step("doc.set", move |p| {
                            assert_eq!(p["version"], version);
                            conflict()
                        })
                    },
                ]
            };
            let mut script = vec![create_until_write(|_| conflict()), reread(5)];
            if !gone {
                script.extend([reread(6), reread(7)]);
                script.push(vec![step("terminal.kill", |p| {
                    assert_eq!(p["terminal"], "t2");
                    // Already gone counts as ended.
                    json!({"error":{"data":{"kind":"not_found"},"message":"no such terminal"}})
                })]);
            }
            let (_dir, app, headers, server) = scripted_core(script);
            let err = handle(State(app), headers, Json(request("new-tab")))
                .await
                .unwrap_err();
            assert_eq!(err.0, StatusCode::CONFLICT);
            assert!(err.1.contains("(t2) was ended"), "{}", err.1);
            assert!(!err.1.contains("orphan"), "{}", err.1);
            server.await.unwrap();
        }
    }
    #[tokio::test]
    async fn ambiguous_create_write_leaves_terminal_unlabeled_and_alive() {
        // Not a conflict: the write may have happened. No retry, label or kill.
        let (_dir, app, headers, server) = scripted_core(vec![create_until_write(
            |_| json!({"error":{"data":{"kind":"internal"},"message":"storage"}}),
        )]);
        let err = handle(State(app), headers, Json(request("new-tab")))
            .await
            .unwrap_err();
        assert_eq!(err.0, StatusCode::BAD_GATEWAY);
        assert!(err.1.contains("orphan terminal t2"));
        assert!(err.1.contains("not killed"));
        server.await.unwrap();
        // A rename starts nothing: its conflict goes straight back to the client.
        let (_dir, app, headers, server) = scripted_core(vec![vec![
            step("doc.get", |_| json!({"result":{"version":4,"value":doc()}})),
            step("doc.set", |_| conflict()),
        ]]);
        let err = handle(State(app), headers, Json(request("rename-tab")))
            .await
            .unwrap_err();
        assert_eq!(err.0, StatusCode::CONFLICT);
        assert!(!err.1.contains("terminal"), "{}", err.1);
        server.await.unwrap();
    }
    #[tokio::test]
    async fn create_runs_to_completion_after_its_client_is_gone() {
        let (started_tx, mut started_rx) = tokio::sync::mpsc::unbounded_channel();
        let mut steps = create_until_write(|_| json!({"result":{"version":5}}));
        steps[2] = step("terminal.run", move |_| {
            started_tx.send(()).unwrap();
            json!({"result":{"address":"t2"}})
        });
        steps.push(step("terminal.label", |p| {
            assert_eq!(p["terminal"], "t2");
            json!({"result":{}})
        }));
        let (_dir, app, headers, server) = scripted_core(vec![steps]);
        let client = tokio::spawn(handle(State(app), headers, Json(request("new-tab"))));
        // What the relay's request timeout does: drop the handler once the shell
        // exists but before its pane is written.
        started_rx.recv().await.unwrap();
        client.abort();
        let _ = client.await;
        // The scripted Core still sees the write and the labels, and nothing else.
        server.await.unwrap();
    }
    #[tokio::test]
    async fn replanned_close_ends_a_terminal_added_meanwhile() {
        let mut r = close_request("close-tab", "p");
        r.pane = None;
        // Another client split a pane into the tab after the first read.
        let mut newer = doc();
        newer["spaces"][0]["tabs"][0]["root"]["children"]
            .as_array_mut()
            .unwrap()
            .push(json!({"id":"r","type":"block","content":{"terminal":"t9"}}));
        let kill = |terminal: &'static str| {
            step("terminal.kill", move |p| {
                assert_eq!(p["terminal"], terminal);
                json!({"result":{"address":terminal,"reason":"killed"}})
            })
        };
        let (_dir, app, headers, server) = scripted_core(vec![
            vec![
                step("doc.get", |_| json!({"result":{"version":4,"value":doc()}})),
                kill("t1"),
                step("doc.set", |_| conflict()),
            ],
            vec![
                step(
                    "doc.get",
                    move |_| json!({"result":{"version":5,"value":newer}}),
                ),
                // t1 is not ended twice; t9 ends before its pane is written away.
                kill("t9"),
                step("doc.set", |p| {
                    assert_eq!(p["version"], 5);
                    assert_eq!(p["value"]["spaces"], json!([]));
                    json!({"result":{"version":6}})
                }),
            ],
        ]);
        let Json(reply) = handle(State(app), headers, Json(r)).await.unwrap();
        assert_eq!(reply["version"], 6);
        assert_eq!(reply["ended"], json!(["t1", "t9"]));
        assert_eq!(reply["closed"], json!({"tab":true,"space":true}));
        server.await.unwrap();
    }
}
