#![forbid(unsafe_code)]

use morrow_updater_policy::{auth, download, launcher, manifest, quiescence, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{collections::BTreeMap, io};

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ManifestOptions {
    platform: String,
    arch: String,
    current_version: String,
    expected_version: Option<String>,
    highest_accepted_version: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Artifact {
    is_file: bool,
    size: u64,
    bytes_read: u64,
    sha256: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Stat {
    kind: String,
    uid: u32,
    gid: u32,
    mode: u32,
}

impl From<Stat> for launcher::Metadata {
    fn from(stat: Stat) -> Self {
        let kind = match stat.kind.as_str() {
            "directory" => launcher::PathKind::Directory,
            "file" => launcher::PathKind::File,
            "symlink" => launcher::PathKind::Symlink,
            _ => launcher::PathKind::Other,
        };
        Self {
            kind,
            uid: stat.uid,
            gid: stat.gid,
            mode: stat.mode,
        }
    }
}

#[derive(Deserialize)]
#[serde(
    tag = "kind",
    rename_all = "kebab-case",
    rename_all_fields = "camelCase"
)]
enum Case {
    Version {
        left: String,
        right: String,
    },
    ArtifactUrl {
        version: String,
        arch: String,
    },
    ManifestUrl {
        version: String,
        arch: String,
    },
    Trust,
    Manifest {
        bytes: Vec<u8>,
        signature: String,
        key: Option<Vec<u8>>,
        options: ManifestOptions,
        artifact: Option<Artifact>,
    },
    Url {
        input: String,
        redirect: bool,
    },
    Redirect {
        input: String,
        location: Option<String>,
        followed: u8,
    },
    Headers,
    Feed,
    Auth {
        message: String,
        status: Option<f64>,
    },
    Admit {
        closed: bool,
        active_parent: bool,
    },
    Prepare {
        closed: bool,
        now_ms: f64,
        timeout_ms: Option<f64>,
    },
    Drain {
        pending: usize,
        now_ms: f64,
        deadline_ms: f64,
    },
    RendererStart {
        window_available: bool,
        already_preparing: bool,
    },
    RendererReply {
        same_sender: bool,
        main_frame: bool,
        nonce: String,
        reply_nonce: Option<String>,
        ok: Value,
    },
    Staging {
        staging: String,
        target: String,
        parent: String,
        real_parent: String,
        parent_stat: Stat,
        stage_stat: Stat,
        uid: u32,
        platform: String,
        acl: String,
    },
    PrivilegedPath {
        path: String,
    },
    PrivatePath {
        stat: Stat,
        directory: bool,
        uid: u32,
    },
    Startup {
        argv: Vec<String>,
        target: String,
        version: String,
        config: Value,
    },
    Environment {
        env: BTreeMap<String, String>,
        run_as_node: bool,
    },
}

fn run(case: Case) -> Result<Value> {
    Ok(match case {
        Case::Version { left, right } => json!(manifest::compare_versions(&left, &right)? as i8),
        Case::ArtifactUrl { version, arch } => json!(manifest::artifact_url(&version, &arch)?),
        Case::ManifestUrl { version, arch } => json!(manifest::manifest_url(&version, &arch)?),
        Case::Trust => json!(manifest::PRODUCTION_KEY.as_spki()),
        Case::Manifest {
            bytes,
            signature,
            key,
            options,
            artifact,
        } => {
            let options = manifest::Options {
                platform: &options.platform,
                arch: &options.arch,
                current_version: &options.current_version,
                expected_version: options.expected_version.as_deref(),
                highest_accepted_version: options.highest_accepted_version.as_deref(),
            };
            let release = match key {
                Some(key) => manifest::verify_manifest_with_key(
                    &bytes,
                    &signature,
                    options,
                    &manifest::TrustedKey::from_ed25519_spki(&key).expect("fixture Ed25519 SPKI"),
                )?,
                None => manifest::verify_manifest(&bytes, &signature, options)?,
            };
            if let Some(artifact) = artifact {
                release.check_artifact_size(artifact.is_file, artifact.size)?;
                release.check_artifact_digest(artifact.bytes_read, &artifact.sha256)?;
                json!(true)
            } else {
                json!({"schemaVersion": 1, "platform": "darwin", "version": release.version(),
                    "arch": release.arch(), "url": release.url(), "size": release.size(), "sha256": release.sha256()})
            }
        }
        Case::Url { input, redirect } => json!(download::allowed_url(&input, redirect)?.as_str()),
        Case::Redirect {
            input,
            location,
            followed,
        } => {
            let current = download::allowed_url(&input, false)?;
            json!(download::redirect_url(&current, location.as_deref(), followed)?.as_str())
        }
        Case::Headers => json!(download::REQUEST_HEADERS
            .into_iter()
            .collect::<BTreeMap<_, _>>()),
        Case::Feed => {
            let feed = auth::GITHUB_FEED;
            json!({"provider": feed.provider, "owner": feed.owner, "repo": feed.repo, "private": feed.private})
        }
        Case::Auth { message, status } => json!(auth::explain_update_error(&message, status)),
        Case::Admit {
            closed,
            active_parent,
        } => {
            quiescence::admit(closed, active_parent)?;
            json!(true)
        }
        Case::Prepare {
            closed,
            now_ms,
            timeout_ms,
        } => json!(quiescence::begin_prepare(closed, now_ms, timeout_ms)?),
        Case::Drain {
            pending,
            now_ms,
            deadline_ms,
        } => json!(match quiescence::drain(pending, now_ms, deadline_ms)? {
            quiescence::Drain::Ready => "ready",
            quiescence::Drain::Wait => "wait",
        }),
        Case::RendererStart {
            window_available,
            already_preparing,
        } => {
            quiescence::renderer_can_prepare(window_available, already_preparing)?;
            json!(true)
        }
        Case::RendererReply {
            same_sender,
            main_frame,
            nonce,
            reply_nonce,
            ok,
        } => json!(match quiescence::renderer_reply(
            same_sender,
            main_frame,
            &nonce,
            reply_nonce.as_deref(),
            ok.as_bool() == Some(true),
        )? {
            quiescence::RendererReply::Ignore => "ignored",
            quiescence::RendererReply::Approve => "approved",
        }),
        Case::PrivilegedPath { path } => json!(launcher::allowed_privileged_path(&path)),
        Case::PrivatePath {
            stat,
            directory,
            uid,
        } => {
            launcher::private_path(stat.into(), directory, uid)?;
            json!(true)
        }
        Case::Staging {
            staging,
            target,
            parent,
            real_parent,
            parent_stat,
            stage_stat,
            uid,
            platform,
            acl,
        } => {
            launcher::validate_staging_location(&staging, &target)?;
            launcher::validate_parent(
                &parent,
                &real_parent,
                parent_stat.into(),
                &platform,
                uid,
                &acl,
            )?;
            launcher::private_path(stage_stat.into(), true, uid)?;
            json!(true)
        }
        Case::Startup {
            argv,
            target,
            version,
            config,
        } => match launcher::startup_arguments(&argv, &target, &version)? {
            None => json!(false),
            Some(receipt) => {
                receipt.check_identity(
                    config["nonce"].as_str(),
                    config["target"].as_str(),
                    config["version"].as_str(),
                )?;
                json!({"receipt": receipt.receipt, "staging": receipt.staging, "nonce": receipt.nonce, "version": receipt.version})
            }
        },
        Case::Environment { env, run_as_node } => {
            json!(launcher::child_environment(&env, run_as_node))
        }
    })
}

fn outcome<T: Serialize>(result: Result<T>) -> Value {
    match result {
        Ok(value) => json!(value),
        Err(error) => json!({"error": error.to_string(), "code": error.code}),
    }
}

fn main() -> std::result::Result<(), Box<dyn std::error::Error>> {
    let cases: Vec<Case> = serde_json::from_reader(io::BufReader::new(io::stdin().lock()))?;
    let actual: Vec<Value> = cases.into_iter().map(|case| outcome(run(case))).collect();
    serde_json::to_writer(io::stdout().lock(), &actual)?;
    Ok(())
}
