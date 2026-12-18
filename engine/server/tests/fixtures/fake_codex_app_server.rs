//! A stand-in for `codex app-server --stdio` used by engine integration tests.
//!
//! Speaks the JSON-RPC requests and notifications the quick-chat runtime
//! depends on, and enforces the ordering the fork does: a `turn/start` for a
//! thread the server has not started fails with `thread not found` (WI-1641),
//! and `thread/start` answers after a short delay while the session is built.

use std::{
    collections::{hash_map::DefaultHasher, HashMap, HashSet},
    env,
    fs::{self, OpenOptions},
    hash::{Hash, Hasher},
    io::{self, BufRead, Write},
    thread,
    time::Duration,
};

use serde_json::{json, Value};

struct PendingStep {
    method: String,
    item: String,
    output: String,
    thread: String,
}

fn append_jsonl(name: &str, value: &Value) {
    if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(name) {
        let _ = writeln!(f, "{value}");
    }
}

fn send(msg: &Value) {
    let mut stdout = io::stdout().lock();
    let _ = writeln!(stdout, "{msg}");
    let _ = stdout.flush();
}

fn read_model() -> String {
    match fs::read_to_string("model") {
        Ok(s) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                "unknown".to_string()
            } else {
                trimmed.to_string()
            }
        }
        Err(_) => "unknown".to_string(),
    }
}

fn write_model(value: &str) {
    let _ = fs::write("model", value);
}

fn agent(text: &str) {
    send(&json!({
        "jsonrpc": "2.0",
        "method": "item/agentMessage/completed",
        "params": { "text": text },
    }));
}

fn turn_end(thread_id: &str, error: Option<&str>) {
    let mut params = serde_json::Map::new();
    params.insert("threadId".to_string(), json!(thread_id));
    params.insert("turn".to_string(), json!({ "id": "turn-1" }));
    if let Some(err) = error {
        params.insert("error".to_string(), json!({ "message": err }));
    }
    send(&json!({
        "jsonrpc": "2.0",
        "method": "turn/completed",
        "params": params,
    }));
}

fn started(method: &str, item_id: &str, command: &str) {
    send(&json!({
        "jsonrpc": "2.0",
        "method": format!("item/{method}/started"),
        "params": { "itemId": item_id, "command": command },
    }));
}

fn completed(method: &str, item_id: &str, output: &str, ok: bool) {
    send(&json!({
        "jsonrpc": "2.0",
        "method": format!("item/{method}/completed"),
        "params": {
            "itemId": item_id,
            "status": if ok { "completed" } else { "failed" },
            "output": output,
        },
    }));
}

fn ask(
    waiting: &mut HashMap<String, PendingStep>,
    request_id: String,
    method: &str,
    command: &str,
    then: PendingStep,
) {
    waiting.insert(request_id.clone(), then);
    send(&json!({
        "jsonrpc": "2.0",
        "id": request_id,
        "method": method,
        "params": { "command": command },
    }));
}

fn answer(decision: &str, step: PendingStep) {
    let allowed = decision == "accept";
    completed(
        &step.method,
        &step.item,
        if allowed { &step.output } else { "" },
        allowed,
    );
    agent("done");
    turn_end(&step.thread, None);
}

fn item_id_for(text: &str) -> String {
    let mut hasher = DefaultHasher::new();
    text.hash(&mut hasher);
    format!("item-{}", hasher.finish() % 100_000)
}

fn value_as_py_str(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Null => "None".to_string(),
        Value::Bool(true) => "True".to_string(),
        Value::Bool(false) => "False".to_string(),
        other => other.to_string(),
    }
}

fn turn(
    model: &str,
    waiting: &mut HashMap<String, PendingStep>,
    slow: &mut HashSet<String>,
    thread_id: &str,
    text: &str,
) {
    let item = item_id_for(text);
    if let Some(command) = text.strip_prefix("run:") {
        started("commandExecution", &item, command);
        let req_id = format!("approval-{item}");
        ask(
            waiting,
            req_id,
            "item/commandExecution/requestApproval",
            command,
            PendingStep {
                method: "commandExecution".to_string(),
                item,
                output: format!("ran {command}"),
                thread: thread_id.to_string(),
            },
        );
    } else if let Some(path) = text.strip_prefix("read:") {
        started("tool", &item, path);
        if path.starts_with('/') {
            let req_id = format!("approval-{item}");
            ask(
                waiting,
                req_id,
                "item/tool/requestUserInput",
                path,
                PendingStep {
                    method: "tool".to_string(),
                    item,
                    output: format!("ran {path}"),
                    thread: thread_id.to_string(),
                },
            );
        } else {
            completed("tool", &item, &format!("ran {path}"), true);
            agent("done");
            turn_end(thread_id, None);
        }
    } else if let Some(url) = text.strip_prefix("fetch:") {
        started("tool", &item, url);
        let req_id = format!("approval-{item}");
        ask(
            waiting,
            req_id,
            "item/tool/requestUserInput",
            url,
            PendingStep {
                method: "tool".to_string(),
                item,
                output: format!("fetched {url}"),
                thread: thread_id.to_string(),
            },
        );
    } else if text == "hostask" {
        let command = "systemctl restart nginx";
        started("commandExecution", &item, command);
        let req_id = format!("approval-{item}");
        ask(
            waiting,
            req_id,
            "item/commandExecution/requestApproval",
            command,
            PendingStep {
                method: "commandExecution".to_string(),
                item,
                output: format!("ran {command}"),
                thread: thread_id.to_string(),
            },
        );
    } else if text == "fail" {
        turn_end(thread_id, Some("400 invalid request"));
    } else if text == "slow" {
        slow.insert(thread_id.to_string());
    } else if text == "ping" {
        agent("pong");
        turn_end(thread_id, None);
    } else {
        agent(&format!("{model}: {text}"));
        turn_end(thread_id, None);
    }
}

fn main() {
    let mut threads: HashSet<String> = HashSet::new();
    let mut waiting: HashMap<String, PendingStep> = HashMap::new();
    let mut slow: HashSet<String> = HashSet::new();

    let argv: Vec<String> = env::args().skip(1).collect();
    append_jsonl("launches.jsonl", &json!(argv));
    let mut env_names: Vec<String> = env::vars().map(|(k, _)| k).collect();
    env_names.sort();
    append_jsonl("env.jsonl", &json!(env_names));

    let mut model = read_model();

    let stdin = io::stdin();
    for line in stdin.lock().lines() {
        let Ok(line) = line else {
            break;
        };
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let Ok(msg) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        let method = msg.get("method").and_then(Value::as_str);
        let rid = msg.get("id").cloned().unwrap_or(Value::Null);
        let params = msg
            .get("params")
            .filter(|v| !v.is_null())
            .cloned()
            .unwrap_or_else(|| json!({}));

        let Some(method) = method else {
            append_jsonl("responses.jsonl", &msg);
            let key = value_as_py_str(&rid);
            if let Some(step) = waiting.remove(&key) {
                let decision = msg
                    .get("result")
                    .and_then(|r| r.get("decision"))
                    .and_then(Value::as_str)
                    .unwrap_or("decline");
                answer(decision, step);
            }
            continue;
        };

        append_jsonl(
            "requests.jsonl",
            &json!({ "method": method, "params": params }),
        );

        match method {
            "initialize" => {
                send(&json!({
                    "jsonrpc": "2.0",
                    "id": rid,
                    "result": { "userAgent": "fake-codex/0" },
                }));
            }
            "thread/start" => {
                thread::sleep(Duration::from_millis(300));
                let thread_id = params
                    .get("threadId")
                    .map(value_as_py_str)
                    .unwrap_or_else(|| "t".to_string());
                threads.insert(thread_id.clone());
                if let Some(m) = params.get("model") {
                    let s = value_as_py_str(m);
                    if !s.is_empty() && s != "None" {
                        model = s;
                        write_model(&model);
                    }
                }
                send(&json!({
                    "jsonrpc": "2.0",
                    "id": rid,
                    "result": { "thread": { "id": thread_id } },
                }));
            }
            "thread/resume" => {
                thread::sleep(Duration::from_millis(300));
                let thread_id = params
                    .get("threadId")
                    .map(value_as_py_str)
                    .unwrap_or_else(|| "t".to_string());
                threads.insert(thread_id.clone());
                send(&json!({
                    "jsonrpc": "2.0",
                    "id": rid,
                    "result": { "thread": { "id": thread_id } },
                }));
            }
            "thread/settings/update" => {
                if let Some(m) = params.get("model") {
                    let s = value_as_py_str(m);
                    if !s.is_empty() && s != "None" {
                        model = s;
                        write_model(&model);
                    }
                }
                send(&json!({
                    "jsonrpc": "2.0",
                    "id": rid,
                    "result": {},
                }));
            }
            "turn/start" => {
                let thread_id_val = params.get("threadId").cloned().unwrap_or(Value::Null);
                let thread_id_opt = thread_id_val.as_str().map(str::to_string);
                if !thread_id_opt
                    .as_deref()
                    .is_some_and(|tid| threads.contains(tid))
                {
                    send(&json!({
                        "jsonrpc": "2.0",
                        "id": rid,
                        "error": {
                            "code": -32600,
                            "message": format!("thread not found: {}", value_as_py_str(&thread_id_val)),
                        },
                    }));
                    continue;
                }
                let thread_id = thread_id_opt.unwrap();
                send(&json!({
                    "jsonrpc": "2.0",
                    "id": rid,
                    "result": { "turn": { "id": "turn-1" } },
                }));
                let text = params
                    .get("input")
                    .and_then(Value::as_array)
                    .and_then(|blocks| blocks.first())
                    .and_then(|b| b.get("text"))
                    .map(value_as_py_str)
                    .unwrap_or_default();
                turn(&model, &mut waiting, &mut slow, &thread_id, &text);
            }
            "turn/interrupt" => {
                let thread_id = params.get("threadId").and_then(Value::as_str);
                send(&json!({
                    "jsonrpc": "2.0",
                    "id": rid,
                    "result": {},
                }));
                if let Some(tid) = thread_id {
                    if slow.remove(tid) {
                        turn_end(tid, Some("interrupted"));
                    }
                }
            }
            _ => {}
        }
    }
}
