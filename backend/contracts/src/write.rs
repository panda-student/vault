use serde::Deserialize;
use std::{collections::BTreeMap, path::PathBuf};

use crate::errors::{AppError, Result};

/// Text that may be left out: an empty string counts as not given.
fn optional<'de, D: serde::Deserializer<'de>>(
    value: D,
) -> std::result::Result<Option<String>, D::Error> {
    let value = Option::<String>::deserialize(value)?;
    Ok(value.filter(|value| !value.is_empty()))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct WriteArgs {
    /// Entry whose group the short placeholders such as `{{password}}` name.
    /// A command that names only handles leaves it out.
    #[serde(default, deserialize_with = "optional")]
    pub credential_id: Option<String>,
    pub service_id: Option<String>,
    /// Required when the entry has more than one credential group.
    pub group_id: Option<String>,
    /// The value `{{credential}}` stands for and the value every target but a
    /// command fills. A command that names only handles leaves it out.
    #[serde(default, deserialize_with = "optional")]
    pub field: Option<String>,
    pub target: Destination,
}

/// A credential named in full inside a placeholder: `{{vault:<entry id>.<group id>.<field>}}`.
/// Listings return one per field, so a model uses a credential without a second
/// call; a handle names its credential and carries no secret.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Handle<'a> {
    pub entry_id: &'a str,
    pub group_id: &'a str,
    pub field: &'a str,
}

impl<'a> Handle<'a> {
    /// The placeholder a listing returns for one field.
    pub fn placeholder(entry_id: &str, group_id: &str, field: &str) -> String {
        format!("{{{{vault:{entry_id}.{group_id}.{field}}}}}")
    }
    /// Whether a placeholder name is meant as a handle, well formed or not.
    pub fn is_name(name: &str) -> bool {
        name.split_once(':')
            .is_some_and(|(namespace, _)| namespace.eq_ignore_ascii_case("vault"))
    }
    /// The handle a placeholder name names; `None` when it is not one or is malformed.
    pub fn parse(name: &'a str) -> Option<Self> {
        let rest = name.strip_prefix("vault:")?;
        let mut parts = rest.split('.');
        let (entry_id, group_id, field) = (parts.next()?, parts.next()?, parts.next()?);
        (parts.next().is_none()
            && ![entry_id, group_id, field]
                .iter()
                .any(|part| part.is_empty()))
        .then_some(Self {
            entry_id,
            group_id,
            field,
        })
    }
}

/// The name inside every `{{...}}` of `text`, in order; `{{` without `}}` is left out.
pub fn placeholders(text: &str) -> impl Iterator<Item = &str> {
    text.split("{{").skip(1).filter_map(|rest| {
        rest.split_once("}}")
            .map(|(inner, _)| inner.split('|').next().unwrap_or("").trim())
    })
}

impl WriteArgs {
    pub fn credential_id(&self) -> Option<&str> {
        self.credential_id.as_deref()
    }
    /// Handles in the order a command uses them: arguments, then environment
    /// values, then standard input. Other targets name none.
    pub fn handles(&self) -> Vec<Handle<'_>> {
        let Destination::Command {
            command,
            env,
            stdin,
            ..
        } = &self.target
        else {
            return Vec::new();
        };
        command
            .iter()
            .chain(env.values())
            .chain(stdin)
            .flat_map(|text| placeholders(text).filter_map(Handle::parse))
            .collect()
    }
    /// Every entry this write uses: `credentialId` first, then the entries its
    /// handles name, each once. Authorization checks all of them.
    pub fn entries(&self) -> Vec<String> {
        self.credential_id
            .iter()
            .cloned()
            .chain(
                self.handles()
                    .iter()
                    .map(|handle| handle.entry_id.to_owned()),
            )
            .fold(Vec::new(), |mut ids, id| {
                if !ids.contains(&id) {
                    ids.push(id);
                }
                ids
            })
    }
    /// Whether the write names what it uses: a command needs `credentialId` or
    /// a handle, every other target `credentialId` with `field`.
    pub fn validate(&self) -> Result<()> {
        if self.is_command() && self.credential_id().is_none() {
            return if self.handles().is_empty() {
                Err(AppError::invalid().with(
                    "command",
                    "command 目标需要至少一个句柄，例如 {{vault:<条目id>.<组id>.token}}（search_entries 的结果里有）；或同时给 credentialId 和 field。",
                ))
            } else {
                Ok(())
            };
        }
        for (field, missing, reason) in [
            (
                "credentialId",
                self.credential_id().is_none(),
                "缺少 credentialId。",
            ),
            (
                "field",
                self.field.is_none(),
                "缺少 field，例如 password、token、account。",
            ),
        ] {
            if missing {
                return Err(AppError::invalid().with(field, reason));
            }
        }
        Ok(())
    }
    pub fn is_file(&self) -> bool {
        matches!(self.target, Destination::File { .. })
    }
    pub fn is_command(&self) -> bool {
        matches!(self.target, Destination::Command { .. })
    }
    pub fn is_auto(&self) -> bool {
        matches!(self.target, Destination::Auto(_))
    }
}

/// One target that vault fills by whichever way works: a browser page over its
/// debugging port, a console program waiting for a password, a named desktop
/// field set through accessibility, then keyboard input into that field.
#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AutoTarget {
    pub port: Option<u16>,
    pub selector: Option<String>,
    pub target_id: Option<String>,
    pub window_title: Option<String>,
    pub field_name: Option<String>,
    pub process_id: Option<u32>,
    pub expected_password: Option<bool>,
    /// Press Enter after a console password; nothing else is submitted.
    #[serde(default)]
    pub submit: bool,
}

/// Fields whose value is a secret. Vault itself injects them into an input, a
/// browser page or a command it runs; they never go to a file another program reads.
pub const SECRET_FIELDS: [&str; 3] = ["password", "token", "secret"];
#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum Destination {
    Input {
        #[serde(rename = "targetId")]
        target_id: String,
    },
    /// A page of a local browser started with a remote debugging port. Vault
    /// connects to that port itself and types the value into the element
    /// `selector` names.
    Browser {
        port: u16,
        selector: String,
        #[serde(rename = "targetId")]
        target_id: Option<String>,
    },
    /// A program vault starts itself. Stored values go where placeholders stand
    /// in `command`, `env` values and `stdin`: handles such as
    /// `{{vault:<entry id>.<group id>.password}}` name any entry, short names
    /// such as `{{password}}` the entry of `credentialId`; vault waits for the
    /// program and returns its output with those values masked.
    Command {
        command: Vec<String>,
        cwd: Option<PathBuf>,
        #[serde(default)]
        env: BTreeMap<String, String>,
        stdin: Option<String>,
        #[serde(rename = "timeoutSeconds")]
        timeout_seconds: Option<u64>,
    },
    File {
        path: PathBuf,
        #[serde(default)]
        mode: FileMode,
        template: Option<String>,
        placeholder: Option<String>,
    },
    Auto(AutoTarget),
}
#[derive(Default, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FileMode {
    #[default]
    Create,
    Replace,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    // 句柄自带条目和凭据组：解析往返一致，格式不对时不当作句柄。
    #[test]
    fn handles_round_trip_and_reject_malformed_names() {
        let text = Handle::placeholder("entry-1", "group-2", "token");
        assert_eq!(text, "{{vault:entry-1.group-2.token}}");
        let parsed = Handle::parse("vault:entry-1.group-2.token").unwrap();
        assert_eq!(
            (parsed.entry_id, parsed.group_id, parsed.field),
            ("entry-1", "group-2", "token")
        );
        for name in [
            "vault:entry-1.group-2",
            "vault:entry-1.group-2.token.extra",
            "vault:entry-1..token",
            "vault:.group-2.token",
            "password",
            "",
        ] {
            assert!(Handle::parse(name).is_none(), "{name}");
        }
        assert!(Handle::is_name("Vault:entry-1.group-2"));
        assert!(!Handle::is_name("password"));
        assert!(!Handle::is_name("a:b"));
    }

    // 占位符名按出现顺序取出，带过滤器的只取名字，未闭合的不算。
    #[test]
    fn placeholder_names_are_listed_in_order() {
        let names: Vec<&str> = placeholders("a {{x|url}} b {{y}} {{z").collect();
        assert_eq!(names, ["x", "y"]);
    }

    // 命令按使用顺序列出句柄；其它目标没有句柄；条目去重且 credentialId 排第一。
    #[test]
    fn command_lists_its_handles_and_entries_in_order() {
        let command = |target: Value| {
            serde_json::from_value::<WriteArgs>(
                json!({"credentialId":"a","field":"token","target":target}),
            )
            .unwrap()
        };
        let args = command(json!({
            "type":"command",
            "command":["prog","{{vault:b.g.password}}","{{vault:a.g.token|json}}"],
            "env":{"T":"{{vault:b.g.token}} {{not-a-handle}}"},
            "stdin":"{{vault:c.default.secret}}"
        }));
        let handles: Vec<_> = args
            .handles()
            .iter()
            .map(|handle| (handle.entry_id, handle.group_id, handle.field))
            .collect();
        assert_eq!(
            handles,
            [
                ("b", "g", "password"),
                ("a", "g", "token"),
                ("b", "g", "token"),
                ("c", "default", "secret")
            ]
        );
        assert_eq!(args.entries(), ["a", "b", "c"]);

        let input = serde_json::from_value::<WriteArgs>(
            json!({"credentialId":"a","field":"token","target":{"type":"input","targetId":"{{vault:b.g.token}}"}}),
        )
        .unwrap();
        assert!(input.handles().is_empty());
    }

    // command 可以只给句柄；其它目标必须有 credentialId 和 field；空字符串等于没给。
    #[test]
    fn a_command_needs_a_credential_id_or_a_handle_and_other_targets_both() {
        let command = |fields: Value| {
            let mut value = fields;
            value["target"] = json!({"type":"command","command":["prog","{{vault:b.g.token}}"]});
            serde_json::from_value::<WriteArgs>(value).unwrap()
        };
        command(json!({})).validate().unwrap();
        let blank = command(json!({"credentialId":"","field":""}));
        assert_eq!(blank.credential_id(), None);
        assert_eq!(blank.field, None);
        blank.validate().unwrap();

        let mut neither = command(json!({}));
        neither.target = Destination::Command {
            command: vec!["prog".into()],
            cwd: None,
            env: BTreeMap::new(),
            stdin: None,
            timeout_seconds: None,
        };
        let error = neither.validate().unwrap_err();
        assert_eq!(error.code, "INVALID_INPUT");
        assert_eq!(error.details.unwrap()[0].field, "command");

        for (fields, missing) in [
            (json!({}), "credentialId"),
            (json!({"credentialId":"a"}), "field"),
        ] {
            let mut value = fields;
            value["target"] = json!({"type":"input","targetId":"t"});
            let error = serde_json::from_value::<WriteArgs>(value)
                .unwrap()
                .validate()
                .unwrap_err();
            assert_eq!(error.details.unwrap()[0].field, missing);
        }
    }
}
