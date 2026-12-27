use crate::inject::{Injector, Target};
use crate::value::value_of;
use serde_json::{Value, json};
use std::{
    fs::{self, OpenOptions},
    io::Write,
};
use vault_contracts::ports::system::SystemPlatform;
use vault_contracts::write::{Destination, FileMode, Selection, WriteArgs};
use vault_contracts::{
    credentials::EntryDetail,
    errors::{AppError, Result},
    filling::AskpassAnswers,
    ports::repository::CredentialReader,
};
use zeroize::Zeroizing;

fn failed(code: &'static str) -> AppError {
    AppError::new(
        code,
        "Local credential write failed; no file contents are returned.",
    )
}
pub(crate) fn execute(
    vault: &dyn CredentialReader,
    windows: &dyn SystemPlatform,
    args: WriteArgs,
) -> Result<Value> {
    args.validate()?;
    // Authorization checked every entry the write names before this ran.
    let referenced = args.entries();
    let primary = args.primary();
    let handles: Vec<Selection> = args
        .handles()
        .iter()
        .map(|handle| handle.selection())
        .collect();
    // A target other than a command writes one value. A window or a page is
    // checked before the value is read, so it is resolved only on demand.
    let single = args.selection();
    let resolve = || -> Result<String> {
        let selection = single.as_ref().ok_or_else(AppError::invalid)?;
        value_of(&vault.get(&selection.entry_id)?, selection)
    };
    let WriteArgs { target, .. } = args;
    match target {
        Destination::Command {
            command,
            cwd,
            env,
            stdin,
            timeout_seconds,
        } => {
            let mut entries = Vec::with_capacity(referenced.len());
            for id in &referenced {
                entries.push(vault.get(id)?);
            }
            // `entries` starts with the entry of `credentialId` when there is one.
            let injector = Injector::command(entries, primary, &handles);
            // git, ssh and sudo ask through a helper rather than reading stdin;
            // vault answers those prompts itself when they match the credential.
            let askpass = askpass_answers(injector.entries(), injector.targets())
                .and_then(|answers| windows.askpass(answers).ok());
            crate::command::execute(
                injector,
                crate::command::CommandSpec {
                    command,
                    cwd,
                    env,
                    stdin,
                    timeout_seconds,
                },
                askpass,
            )
        }
        Destination::Auto(target) => {
            // A prompt naming any other host than the credential's own is not answered.
            let entry_id = &single.as_ref().ok_or_else(AppError::invalid)?.entry_id;
            let hosts = entry_hosts(&vault.get(entry_id)?);
            crate::auto::fill(windows, target, &hosts, resolve)
        }
        Destination::File {
            path,
            mode,
            template,
            placeholder,
        } => {
            // A password or token is only ever put in by vault itself: into a
            // program it runs or a field it fills. Written to a file it would
            // be read back by whatever runs next.
            if single
                .as_ref()
                .is_some_and(|selection| selection.is_secret())
            {
                return Err(AppError::new(
                    "SECRET_FILE_WRITE_FORBIDDEN",
                    "密码和 token 不能写进文件。需要它的程序请用 command 目标让 vault 自己运行并注入（环境变量、参数占位符或标准输入），登录网页请用 auto 目标。",
                ));
            }
            // Absolute local paths only: no shell, script, clipboard or URL transport.
            if !path.is_absolute() || path.file_name().is_none() {
                return Err(failed("ABSOLUTE_FILE_PATH_REQUIRED"));
            }
            let marker = placeholder.as_deref().unwrap_or("{{credential}}");
            if marker.is_empty() || marker.len() > 4096 {
                return Err(AppError::invalid());
            }
            let existing = matches!(mode, FileMode::Replace);
            let source = Zeroizing::new(if existing {
                if template.is_some() {
                    return Err(AppError::invalid());
                }
                let metadata =
                    fs::symlink_metadata(&path).map_err(|_| failed("FILE_UNAVAILABLE"))?;
                if !metadata.is_file()
                    || metadata.permissions().readonly()
                    || metadata.len() > 4 * 1024 * 1024
                {
                    return Err(failed("FILE_NOT_WRITABLE"));
                }
                fs::read_to_string(&path).map_err(|_| failed("UTF8_FILE_REQUIRED"))?
            } else {
                template.unwrap_or_else(|| "{{credential}}".into())
            });
            if source.len() > 4 * 1024 * 1024 || source.matches(marker).count() != 1 {
                return Err(failed("PLACEHOLDER_MUST_OCCUR_ONCE"));
            }
            let value = Zeroizing::new(resolve()?);
            let rendered = Zeroizing::new(source.replacen(marker, &value, 1));
            if existing {
                // Stage alongside destination, then atomically replace; no partial
                // original file on write failure. Remove the staging file on errors.
                let temporary =
                    path.with_file_name(format!(".vault-write-{}.tmp", uuid::Uuid::new_v4()));
                let result = (|| {
                    let mut file = OpenOptions::new()
                        .write(true)
                        .create_new(true)
                        .open(&temporary)
                        .map_err(|_| failed("FILE_NOT_WRITABLE"))?;
                    file.write_all(rendered.as_bytes())
                        .and_then(|_| file.sync_all())
                        .map_err(|_| failed("FILE_WRITE_FAILED"))?;
                    drop(file);
                    // Detect changes while resolving the credential before replacing.
                    let current = Zeroizing::new(
                        fs::read_to_string(&path).map_err(|_| failed("FILE_UNAVAILABLE"))?,
                    );
                    if *current != *source {
                        return Err(failed("FILE_CHANGED"));
                    }
                    windows.replace_file(&path, &temporary)?;
                    Ok(())
                })();
                if result.is_err() {
                    let _ = fs::remove_file(&temporary);
                }
                result?;
            } else {
                let mut file = OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(&path)
                    .map_err(|_| failed("FILE_EXISTS_OR_NOT_WRITABLE"))?;
                if file
                    .write_all(rendered.as_bytes())
                    .and_then(|_| file.sync_all())
                    .is_err()
                {
                    drop(file);
                    let _ = fs::remove_file(&path);
                    return Err(failed("FILE_WRITE_FAILED"));
                }
            }
            Ok(json!({"status":"file_written"}))
        }
    }
}

/// Hosts a credential belongs to: its website, its API addresses and its
/// database host. A prompt naming any other host is not answered.
pub(crate) fn entry_hosts(entry: &EntryDetail) -> Vec<String> {
    let mut hosts = Vec::new();
    let mut add = |value: &str| {
        let value = value.trim();
        if value.is_empty() {
            return;
        }
        let host = url::Url::parse(value)
            .ok()
            .and_then(|url| url.host_str().map(str::to_owned))
            .or_else(|| {
                url::Url::parse(&format!("https://{value}"))
                    .ok()
                    .and_then(|url| url.host_str().map(str::to_owned))
            });
        if let Some(host) = host {
            let host = host.trim_matches(['[', ']']).to_lowercase();
            if !host.is_empty() && !hosts.contains(&host) {
                hosts.push(host);
            }
        }
    };
    add(&entry.summary.url);
    for service in &entry.summary.services {
        add(&service.url);
    }
    if let Some(database) = &entry.summary.database {
        add(&database.host);
    }
    hosts
}

/// The account and secret an askpass helper may hand out: those of the first
/// group the command names that holds a secret, or `None` when none does.
fn askpass_answers<'a>(
    entries: &[EntryDetail],
    targets: impl Iterator<Item = &'a Target>,
) -> Option<AskpassAnswers> {
    for (index, group_id) in targets {
        let Some(group) = entries
            .get(*index)
            .and_then(|entry| entry.group(group_id.as_deref()).ok())
        else {
            continue;
        };
        // A group without a password or token is passed over for the next one.
        let Some(secret) = group
            .field("secret")
            .ok()
            .filter(|secret| !secret.is_empty())
            .map(Zeroizing::new)
        else {
            continue;
        };
        let account = group
            .field("account")
            .ok()
            .filter(|account| !account.is_empty())
            .map(Zeroizing::new);
        return Some(AskpassAnswers {
            account,
            secret,
            hosts: entry_hosts(&entries[*index]),
        });
    }
    None
}
