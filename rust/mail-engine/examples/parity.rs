use morrow_mail_engine::{actions, discovery, idle, provider, queue};
use serde::Deserialize;
use serde_json::{json, value::RawValue, Value};
use std::{collections::BTreeMap, io};

#[derive(Deserialize)]
struct Xml {
    url: String,
    body: String,
}

#[derive(Default, Deserialize)]
struct Lookup {
    #[serde(default)]
    mx: Vec<discovery::Mx>,
    #[serde(default)]
    xml: BTreeMap<String, Xml>,
    #[serde(default)]
    srv: BTreeMap<String, Vec<discovery::Srv>>,
    #[serde(skip)]
    calls: Vec<Value>,
}

impl discovery::Lookup for Lookup {
    fn mx(&mut self, domain: &str, timeout: u64) -> Vec<discovery::Mx> {
        self.calls.push(json!(["mx", domain, timeout]));
        std::mem::take(&mut self.mx)
    }

    fn xml(&mut self, url: &str, timeout: u64) -> Option<(String, String)> {
        self.calls.push(json!(["xml", url, timeout]));
        self.xml.remove(url).map(|xml| (xml.url, xml.body))
    }

    fn srv(&mut self, name: &str, timeout: u64) -> Vec<discovery::Srv> {
        self.calls.push(json!(["srv", name, timeout]));
        self.srv.remove(name).unwrap_or_default()
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", tag = "op")]
enum Step {
    Enqueue {
        epoch: u64,
        background: bool,
        key: Option<String>,
        aborted: bool,
    },
    Cancel {
        id: u64,
    },
    Reserve,
    Start {
        id: u64,
        epoch: u64,
    },
    Finish {
        id: u64,
    },
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", tag = "op")]
enum Case {
    Discovery {
        email: String,
        lookup: Lookup,
    },
    Idle {
        disconnects: usize,
    },
    Provider {
        method: String,
        redirect: String,
        headers: BTreeMap<String, String>,
        body: Option<String>,
        statuses: Vec<u16>,
    },
    Folders {
        paths: Vec<String>,
        active: String,
        cursor: i64,
        visited: Vec<String>,
        find: String,
    },
    Queue {
        steps: Vec<Step>,
    },
    Action {
        exists: bool,
        newer: bool,
        issued: bool,
        failed: bool,
    },
}

fn run(case: Case) -> Value {
    match case {
        Case::Discovery { email, mut lookup } => {
            let result = discovery::discover(&email, &mut lookup);
            json!({ "result": result, "calls": lookup.calls })
        }
        Case::Idle { disconnects } => {
            let mut session = idle::Session::default();
            let delays: Vec<_> = (0..disconnects)
                .map(|_| {
                    session.start_idle();
                    assert_eq!(session.idle_finished(true, 0, 0), idle::Outcome::Closed);
                    session.retry_delay(true, false, false, false).unwrap()
                })
                .collect();
            let heartbeat = session.start_idle();
            session.request_renewal();
            assert_eq!(
                session.idle_finished(false, 0, heartbeat),
                idle::Outcome::Renew
            );
            let after = session.retry_delay(true, false, false, false).unwrap();
            json!({ "delays": delays, "heartbeat": heartbeat, "after": after })
        }
        Case::Provider {
            method,
            redirect,
            headers,
            body,
            statuses,
        } => {
            let body = body.map(|json| RawValue::from_string(json).unwrap());
            let mut retry = provider::Retry::default();
            let mut requests = Vec::new();
            for status in statuses {
                let credential = if requests.is_empty() {
                    "synthetic-v1"
                } else {
                    "synthetic-v2"
                };
                let request =
                    provider::request(&method, &redirect, &headers, credential, body.as_deref());
                requests.push(json!({
                    "method": request.method,
                    "redirect": request.redirect,
                    "timeout": request.timeout_ms,
                    "headers": request.headers,
                    "body": request.body,
                }));
                if !retry.refresh_after(request.method, true, status) {
                    break;
                }
            }
            json!(requests)
        }
        Case::Folders {
            paths,
            active,
            cursor,
            visited,
            find,
        } => {
            let paths: Vec<_> = paths.iter().map(String::as_str).collect();
            let visited: Vec<_> = visited.iter().map(String::as_str).collect();
            json!(queue::folders(&paths, &active, cursor, &visited, &find))
        }
        Case::Queue { steps } => {
            let mut lane = queue::Lane::default();
            Value::Array(
                steps
                    .into_iter()
                    .map(|step| match step {
                        Step::Enqueue {
                            epoch,
                            background,
                            key,
                            aborted,
                        } => json!(lane.enqueue(epoch, background, key, aborted)),
                        Step::Cancel { id } => json!(lane.cancel(id)),
                        Step::Reserve => json!(lane.reserve()),
                        Step::Start { id, epoch } => json!(lane.start(id, epoch)),
                        Step::Finish { id } => json!(lane.finish(id)),
                    })
                    .collect(),
            )
        }
        Case::Action {
            exists,
            newer,
            issued,
            failed,
        } => json!(actions::after_publish(exists, newer, issued, failed)),
    }
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let cases: Vec<Case> = serde_json::from_reader(io::stdin().lock())?;
    let answers: Vec<_> = cases.into_iter().map(run).collect();
    serde_json::to_writer(io::stdout().lock(), &answers)?;
    Ok(())
}
