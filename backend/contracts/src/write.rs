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

/// Fields of the entry itself rather than of one credential group. `service_url`
/// is among them: a handle names its API address in place of a group.
fn entry_level(field: &str) -> bool {
    [
        "url",
        "host",
        "port",
        "database_name",
        "database_type",
        "service_url",
    ]
    .iter()
    .any(|known| field.eq_ignore_ascii_case(known))
}

/// One stored value a write uses, however it was named: its entry, its
/// credential group and its field. `service_id` picks the address `service_url`
/// means; a field of the entry itself has no group.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Selection {
    pub entry_id: String,
    pub group_id: Option<String>,
    pub service_id: Option<String>,
    pub field: String,
}

impl Selection {
    /// A password or token, alone or inside `basic`: masked in every answer and
    /// never written to a file. Accounts, addresses and connection details are
    /// metadata the caller may see.
    pub fn is_secret(&self) -> bool {
        matches!(
            self.field.as_str(),
            "password" | "token" | "secret" | "basic"
        )
    }
}

/// A credential named in full inside a placeholder: `{{vault:<entry id>.<group id>.<field>}}`.
/// A field of the entry itself leaves the group out, `{{vault:<entry id>.<field>}}`,
/// and `service_url` names an API address in its place. Listings return one
/// per field, so a model uses a credential without a second call; a handle
/// names its credential and carries no secret.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Handle<'a> {
    pub entry_id: &'a str,
    /// The group id, or the service id when the field is `service_url`.
    pub scope: Option<&'a str>,
    pub field: &'a str,
}

impl<'a> Handle<'a> {
    /// The placeholder a listing returns for one field of a group.
    pub fn placeholder(entry_id: &str, group_id: &str, field: &str) -> String {
        ["{{vault:", entry_id, ".", group_id, ".", field, "}}"].concat()
    }
    /// Whether a placeholder name is meant as a handle, well formed or not.
    pub fn is_name(name: &str) -> bool {
        name.split_once(':')
            .is_some_and(|(namespace, _)| namespace.eq_ignore_ascii_case("vault"))
    }
    /// The handle a placeholder name names; `None` when it is not one, is
    /// malformed, or names a group's field without the group.
    pub fn parse(name: &'a str) -> Option<Self> {
        let rest = name.strip_prefix("vault:")?;
        let mut parts = rest.split('.');
        let (entry_id, scope, field) =
            match (parts.next(), parts.next(), parts.next(), parts.next()) {
                (Some(entry_id), Some(field), None, None) if entry_level(field) => {
                    (entry_id, None, field)
                }
                (Some(entry_id), Some(scope), Some(field), None) => (entry_id, Some(scope), field),
                _ => return None,
            };
        ([entry_id, field].iter().all(|part| !part.is_empty())
            && scope.is_none_or(|scope| !scope.is_empty()))
        .then_some(Self {
            entry_id,
            scope,
            field,
        })
    }
    /// The value this handle names. Ids keep their case; a field name does not.
    pub fn selection(&self) -> Selection {
        let scope = self.scope.map(str::to_owned);
        let (group_id, service_id) = if self.field.eq_ignore_ascii_case("service_url") {
            (None, scope)
        } else {
            (scope, None)
        };
        Selection {
            entry_id: self.entry_id.to_owned(),
            group_id,
            service_id,
            field: self.field.to_ascii_lowercase(),
        }
    }
}

/// The one handle a `value` holds, exactly as a listing returned it: a filter
/// belongs to a template, and a write fills the value as stored.
pub fn handle_of(value: &str) -> Option<Handle<'_>> {
    let inner = value.trim().strip_prefix("{{")?.strip_suffix("}}")?.trim();
    (!inner.contains('|'))
        .then(|| Handle::parse(inner))
        .flatten()
}

/// The name inside every `{{...}}` of `text`, in order; `{{` without `}}` is left out.
pub fn placeholders(text: &str) -> impl Iterator<Item = &str> {
    text.split("{{").skip(1).filter_map(|rest| {
        rest.split_once("}}")
            .map(|(inner, _)| inner.split('|').next().unwrap_or("").trim())
    })
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct WriteArgs {
    /// The value a target other than a command writes: one handle, as a
    /// listing returned it. The reference spelling below names the same value.
    #[serde(default, deserialize_with = "optional")]
    pub value: Option<String>,
    /// Entry whose group the short placeholders in a command name, and, with
    /// `field`, the value of any target. The reference spelling, accepted
    /// beside `value` until every caller names values by handle.
    #[serde(default, deserialize_with = "optional")]
    pub credential_id: Option<String>,
    pub service_id: Option<String>,
    /// With `credentialId`, when the entry has more than one credential group.
    pub group_id: Option<String>,
    /// With `credentialId`: the value every target but a command fills, and
    /// what `{{credential}}` stands for in a command.
    #[serde(default, deserialize_with = "optional")]
    pub field: Option<String>,
    pub target: Destination,
}

impl WriteArgs {
    pub fn credential_id(&self) -> Option<&str> {
        self.credential_id.as_deref()
    }
    /// The entry of `credentialId` with its `field`, when both are given.
    pub fn primary(&self) -> Option<Selection> {
        Some(Selection {
            entry_id: self.credential_id.clone()?,
            group_id: self.group_id.clone(),
            service_id: self.service_id.clone(),
            field: self.field.clone()?,
        })
    }
    /// The value a target other than a command writes: `value` names it, else
    /// `credentialId` with `field`. `None` for a command.
    pub fn selection(&self) -> Option<Selection> {
        if self.is_command() {
            return None;
        }
        self.value
            .as_deref()
            .and_then(handle_of)
            .map(|handle| handle.selection())
            .or_else(|| self.primary())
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
    /// Every entry this write uses: the value it writes, then the entries the
    /// handles of a command name, each once. Authorization checks all of them.
    pub fn entries(&self) -> Vec<String> {
        let named: Vec<String> = if self.is_command() {
            self.credential_id
                .iter()
                .cloned()
                .chain(
                    self.handles()
                        .iter()
                        .map(|handle| handle.entry_id.to_owned()),
                )
                .collect()
        } else {
            self.selection()
                .into_iter()
                .map(|value| value.entry_id)
                .collect()
        };
        named.into_iter().fold(Vec::new(), |mut ids, id| {
            if !ids.contains(&id) {
                ids.push(id);
            }
            ids
        })
    }
    /// Whether the write names what it uses, in one spelling: a command needs
    /// `credentialId` with `field`, or at least one handle, and no `value`;
    /// every other target needs `value`, or `credentialId` with `field`.
    pub fn validate(&self) -> Result<()> {
        for (name, given) in [
            ("groupId", self.group_id.is_some()),
            ("serviceId", self.service_id.is_some()),
        ] {
            if given && self.credential_id().is_none() {
                return Err(AppError::invalid().with(
                    name,
                    "groupId 和 serviceId 跟 credentialId 一起用；句柄已自带凭据组和 API 地址。",
                ));
            }
        }
        if let Some(value) = &self.value {
            if self.is_command() {
                return Err(
                    AppError::invalid().with("value", "command 的值由占位符指名，不传 value。")
                );
            }
            if self.credential_id().is_some() {
                return Err(
                    AppError::invalid().with("value", "value 与 credentialId、field 只给一种。")
                );
            }
            if handle_of(value).is_none() {
                return Err(AppError::invalid().with(
                    "value",
                    "value 要写一个句柄，例如 {{vault:<条目id>.<组id>.password}}（search_entries 的 handles 里有）；条目自己的字段不带组，例如 {{vault:<条目id>.host}}。",
                ));
            }
            return Ok(());
        }
        // A command names its values in its own text: handles are enough, and
        // short names need the entry of `credentialId`.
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
/// field set through accessibility, then keystrokes into a captured field.
#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AutoTarget {
    pub port: Option<u16>,
    pub selector: Option<String>,
    /// A page of the browser, or a field capture_fill_target captured.
    pub target_id: Option<String>,
    pub window_title: Option<String>,
    pub field_name: Option<String>,
    pub process_id: Option<u32>,
    pub expected_password: Option<bool>,
    /// Press Enter after a console password; nothing else is submitted.
    #[serde(default)]
    pub submit: bool,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum Destination {
    Auto(AutoTarget),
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
}
#[derive(Debug, Default, Deserialize)]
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
            (parsed.entry_id, parsed.scope, parsed.field),
            ("entry-1", Some("group-2"), "token")
        );
        assert_eq!(
            parsed.selection(),
            Selection {
                entry_id: "entry-1".into(),
                group_id: Some("group-2".into()),
                service_id: None,
                field: "token".into(),
            }
        );
        for name in [
            "vault:entry-1.group-2",
            "vault:entry-1.group-2.token.extra",
            "vault:entry-1..token",
            "vault:.group-2.token",
            "vault:entry-1..token",
            // A group's field is not named without its group.
            "vault:entry-1.password",
            "vault:entry-1.basic",
            "password",
            "",
        ] {
            assert!(Handle::parse(name).is_none(), "{name}");
        }
        assert!(Handle::is_name("Vault:entry-1.group-2"));
        assert!(!Handle::is_name("password"));
        assert!(!Handle::is_name("a:b"));
    }

    // 条目自己的字段不带组；service_url 的中段是 API 地址的 id；字段名不分大小写，id 分。
    #[test]
    fn entry_fields_are_named_without_a_group() {
        let host = Handle::parse("vault:Entry-1.host").unwrap().selection();
        assert_eq!(host.group_id, None);
        assert_eq!(host.field, "host");
        let service = Handle::parse("vault:Entry-1.Svc-2.Service_URL")
            .unwrap()
            .selection();
        assert_eq!(
            (service.group_id.as_deref(), service.service_id.as_deref()),
            (None, Some("Svc-2"))
        );
        assert_eq!(service.field, "service_url");
        // One address only: the service may be left out too.
        assert!(Handle::parse("vault:entry-1.service_url").is_some());
        assert!(handle_of(" {{vault:e.g.password}} \n").is_some());
        for value in [
            "{{vault:e.g.password|base64}}",
            "{{vault:e.g.password}} {{vault:e.g.token}}",
            "vault:e.g.password",
            "{{password}}",
            "",
        ] {
            assert!(handle_of(value).is_none(), "{value}");
        }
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
            "stdin":"{{vault:c.default.secret}} {{vault:d.host}}"
        }));
        let handles: Vec<_> = args
            .handles()
            .iter()
            .map(|handle| (handle.entry_id, handle.scope, handle.field))
            .collect();
        assert_eq!(
            handles,
            [
                ("b", Some("g"), "password"),
                ("a", Some("g"), "token"),
                ("b", Some("g"), "token"),
                ("c", Some("default"), "secret"),
                ("d", None, "host")
            ]
        );
        assert_eq!(args.entries(), ["a", "b", "c", "d"]);

        let file = serde_json::from_value::<WriteArgs>(
            json!({"value":"{{vault:b.g.token}}","target":{"type":"file","path":"out.txt"}}),
        )
        .unwrap();
        assert!(file.handles().is_empty());
    }

    // 单值目标用 value 句柄或引用式指名同一个值；两种写法都是同一个 Selection。
    #[test]
    fn a_single_value_target_names_its_value_by_handle_or_reference() {
        let file = |fields: Value| {
            let mut value = fields;
            value["target"] = json!({"type":"file","path":"out.txt"});
            serde_json::from_value::<WriteArgs>(value).unwrap()
        };
        let selection = Selection {
            entry_id: "b".into(),
            group_id: Some("g".into()),
            service_id: None,
            field: "token".into(),
        };
        let by_handle = file(json!({"value":"{{vault:b.g.token}}"}));
        assert_eq!(by_handle.selection(), Some(selection.clone()));
        assert_eq!(by_handle.entries(), ["b"]);
        by_handle.validate().unwrap();
        assert_eq!(
            file(json!({"credentialId":"b","groupId":"g","field":"token"})).selection(),
            Some(selection)
        );
        assert_eq!(
            file(json!({"credentialId":"b","field":"service_url","serviceId":"s"})).selection(),
            Some(Selection {
                entry_id: "b".into(),
                group_id: None,
                service_id: Some("s".into()),
                field: "service_url".into(),
            })
        );
        assert_eq!(
            file(json!({"value":"{{vault:b.host}}"}))
                .selection()
                .unwrap()
                .field,
            "host"
        );
        let blank = file(json!({"value":"","credentialId":"b","field":"token"}));
        assert_eq!(blank.value, None);
        blank.validate().unwrap();
    }

    // 两种写法不能混；value 只收一个句柄；groupId/serviceId 不单独出现。
    #[test]
    fn the_two_spellings_are_never_mixed() {
        let error = |fields: Value| {
            let mut value = fields;
            value["target"] = json!({"type":"file","path":"out.txt"});
            let error = serde_json::from_value::<WriteArgs>(value)
                .unwrap()
                .validate()
                .unwrap_err();
            (error.code, error.details.unwrap()[0].field.clone())
        };
        assert_eq!(
            error(json!({"value":"{{vault:b.g.token}}","credentialId":"b","field":"token"})),
            ("INVALID_INPUT".into(), "value".into())
        );
        for bad in [
            "{{password}}",
            "{{vault:b.password}}",
            "{{vault:b.g.token|url}}",
            "b",
        ] {
            assert_eq!(
                error(json!({"value":bad})),
                ("INVALID_INPUT".into(), "value".into()),
                "{bad}"
            );
        }
        for (name, stray) in [("groupId", "g"), ("serviceId", "s")] {
            let mut fields = json!({name:stray});
            fields["value"] = json!("{{vault:b.g.token}}");
            assert_eq!(
                error(fields.clone()),
                ("INVALID_INPUT".into(), name.into()),
                "{fields}"
            );
            let mut command = json!({name:stray});
            command["target"] = json!({"type":"command","command":["prog","{{vault:b.g.token}}"]});
            let error = serde_json::from_value::<WriteArgs>(command)
                .unwrap()
                .validate()
                .unwrap_err();
            assert_eq!(error.details.unwrap()[0].field, name);
        }
        let mut command = json!({"value":"{{vault:b.g.token}}"});
        command["target"] = json!({"type":"command","command":["prog"]});
        let error = serde_json::from_value::<WriteArgs>(command)
            .unwrap()
            .validate()
            .unwrap_err();
        assert_eq!(error.details.unwrap()[0].field, "value");
    }

    // command 可以只给句柄；其它目标必须有 value 或 credentialId 加 field；空字符串等于没给。
    #[test]
    fn a_command_needs_a_credential_entry_or_a_handle_and_other_targets_a_value() {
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
            value["target"] = json!({"type":"auto","targetId":"t"});
            let error = serde_json::from_value::<WriteArgs>(value)
                .unwrap()
                .validate()
                .unwrap_err();
            assert_eq!(error.details.unwrap()[0].field, missing);
        }
    }

    // 窗口填写只有 auto 一种目标：browser 和 input 不再是目标类型。
    #[test]
    fn browser_and_input_are_no_longer_target_types() {
        for kind in ["browser", "input"] {
            let error = serde_json::from_value::<WriteArgs>(
                json!({"value":"{{vault:b.g.token}}","target":{"type":kind,"targetId":"t"}}),
            )
            .unwrap_err();
            assert!(error.to_string().contains("unknown variant"), "{kind}");
        }
        let page = serde_json::from_value::<WriteArgs>(
            json!({"value":"{{vault:b.g.password}}","target":{"type":"auto","port":9222,"selector":"input[type=password]"}}),
        )
        .unwrap();
        assert!(page.is_auto());
        page.validate().unwrap();
    }
}
