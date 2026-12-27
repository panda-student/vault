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

/// One stored value a write uses: its entry, its credential group and its
/// field. `service_id` picks the address `service_url` means; a field of the
/// entry itself has no group.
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

/// The names a command template used before handles named one credential in
/// full. They are refused rather than handed to a program as text: a password
/// literally set to `{{password}}` would fail where nobody looks.
pub const RETIRED_NAMES: [&str; 6] = [
    "account",
    "password",
    "token",
    "secret",
    "credential",
    "basic",
];

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct WriteArgs {
    /// The value a target other than a command writes: one handle, exactly as
    /// a listing returned it. A command names its values in its own text.
    #[serde(default, deserialize_with = "optional")]
    pub value: Option<String>,
    pub target: Destination,
}

impl WriteArgs {
    /// The value a target other than a command writes; `None` for a command.
    pub fn selection(&self) -> Option<Selection> {
        if self.is_command() {
            return None;
        }
        self.value
            .as_deref()
            .and_then(handle_of)
            .map(|handle| handle.selection())
    }
    /// The texts a command holds: its arguments, environment values, then
    /// standard input. Other targets hold none.
    fn command_texts(&self) -> Option<impl Iterator<Item = &str>> {
        let Destination::Command {
            command,
            env,
            stdin,
            ..
        } = &self.target
        else {
            return None;
        };
        Some(
            command
                .iter()
                .map(String::as_str)
                .chain(env.values().map(String::as_str))
                .chain(stdin.as_deref()),
        )
    }
    /// Handles in the order a command uses them. Other targets name none.
    pub fn handles(&self) -> Vec<Handle<'_>> {
        self.command_texts()
            .into_iter()
            .flatten()
            .flat_map(|text| placeholders(text).filter_map(Handle::parse))
            .collect()
    }
    /// Every entry this write uses: the one its handles name, each once.
    /// Authorization checks all of them.
    pub fn entries(&self) -> Vec<String> {
        let named: Vec<String> = if self.is_command() {
            self.handles()
                .iter()
                .map(|handle| handle.entry_id.to_owned())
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
    /// Whether the write names what it uses: a command needs a handle and no
    /// `value`; every other target needs `value`, one handle.
    pub fn validate(&self) -> Result<()> {
        if self.is_command() {
            if self.value.is_some() {
                return Err(
                    AppError::invalid().with("value", "command 的值由句柄指名，不传 value。")
                );
            }
            // A handle meant but malformed is reported where it stands.
            let named = self.command_texts().is_some_and(|texts| {
                texts
                    .into_iter()
                    .any(|text| placeholders(text).any(Handle::is_name))
            });
            return if named {
                Ok(())
            } else {
                Err(AppError::invalid().with(
                    "command",
                    "command 目标至少要有一个句柄，例如 {{vault:<条目id>.<组id>.token}}（search_entries 的 handles 里有）。",
                ))
            };
        }
        if self.selection().is_some() {
            return Ok(());
        }
        Err(AppError::invalid().with(
            "value",
            "value 要写一个句柄，例如 {{vault:<条目id>.<组id>.password}}（search_entries 的 handles 里有）；条目自己的字段不带组，例如 {{vault:<条目id>.host}}。",
        ))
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
    /// A program vault starts itself. Stored values go where handles stand in
    /// `command`, `env` values and `stdin`, such as
    /// `{{vault:<entry id>.<group id>.password}}`; vault waits for the program
    /// and returns its output with those values masked.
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
        /// The marker in the template or the existing file that the value
        /// replaces; `{{value}}` when left out.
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

    // 命令按使用顺序列出句柄和条目（去重）；其它目标没有句柄。
    #[test]
    fn command_lists_its_handles_and_entries_in_order() {
        let args = serde_json::from_value::<WriteArgs>(json!({
            "target":{"type":"command",
            "command":["prog","{{vault:b.g.password}}","{{vault:a.g.token|json}}"],
            "env":{"T":"{{vault:b.g.token}} {{not-a-handle}}"},
            "stdin":"{{vault:c.default.secret}} {{vault:d.host}}"}
        }))
        .unwrap();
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
        assert_eq!(args.entries(), ["b", "a", "c", "d"]);
        assert!(args.selection().is_none());

        let file = serde_json::from_value::<WriteArgs>(
            json!({"value":"{{vault:b.g.token}}","target":{"type":"file","path":"out.txt"}}),
        )
        .unwrap();
        assert!(file.handles().is_empty());
        assert_eq!(file.entries(), ["b"]);
    }

    // 单值目标用 value 句柄指名要写入的值：条目、组或 API 地址、字段都由句柄给出。
    #[test]
    fn a_single_value_target_names_its_value_by_handle() {
        let file = |fields: Value| {
            let mut value = fields;
            value["target"] = json!({"type":"file","path":"out.txt"});
            serde_json::from_value::<WriteArgs>(value).unwrap()
        };
        assert_eq!(
            file(json!({"value":"{{vault:b.g.token}}"})).selection(),
            Some(Selection {
                entry_id: "b".into(),
                group_id: Some("g".into()),
                service_id: None,
                field: "token".into(),
            })
        );
        assert_eq!(
            file(json!({"value":"{{vault:b.s.service_url}}"})).selection(),
            Some(Selection {
                entry_id: "b".into(),
                group_id: None,
                service_id: Some("s".into()),
                field: "service_url".into(),
            })
        );
        assert_eq!(
            file(json!({"value":"{{vault:B.Host}}"}))
                .selection()
                .unwrap()
                .field,
            "host"
        );
        // 空字符串等于没给。
        assert_eq!(file(json!({"value":""})).value, None);
    }

    // 引用式写法已删除：多出来的参数不被接受。
    #[test]
    fn the_reference_spelling_is_not_accepted() {
        for fields in [
            json!({"credentialId":"b","field":"token"}),
            json!({"value":"{{vault:b.g.token}}","groupId":"g"}),
            json!({"value":"{{vault:b.g.token}}","credentialId":"b","field":"token"}),
        ] {
            let mut value = fields;
            value["target"] = json!({"type":"file","path":"out.txt"});
            let error = serde_json::from_value::<WriteArgs>(value).unwrap_err();
            assert!(error.to_string().contains("unknown field"), "{error}");
        }
    }

    // command 至少要有一个句柄且不传 value；其它目标必须有 value，且只能是一个句柄。
    #[test]
    fn a_command_needs_a_handle_and_other_targets_a_value() {
        let command = |fields: Value| {
            let mut value = fields;
            value["target"] = json!({"type":"command","command":["prog","{{vault:b.g.token}}"]});
            serde_json::from_value::<WriteArgs>(value).unwrap()
        };
        command(json!({})).validate().unwrap();

        let command_without = |text: &str| {
            let mut args = command(json!({}));
            args.target = Destination::Command {
                command: vec!["prog".into(), text.into()],
                cwd: None,
                env: BTreeMap::new(),
                stdin: None,
                timeout_seconds: None,
            };
            args
        };
        let error = command_without("{{other}}").validate().unwrap_err();
        assert_eq!(error.code, "INVALID_INPUT");
        assert_eq!(error.details.unwrap()[0].field, "command");
        // 格式不对的句柄留给渲染处报错，那里能指出它。
        command_without("{{vault:b.password}}").validate().unwrap();

        let with_value = command(json!({"value":"{{vault:b.g.token}}"}));
        let error = with_value.validate().unwrap_err();
        assert_eq!(error.details.unwrap()[0].field, "value");

        for fields in [
            json!({}),
            json!({"value":"{{password}}"}),
            json!({"value":"{{vault:b.password}}"}),
            json!({"value":"{{vault:b.g.token|url}}"}),
        ] {
            let mut value = fields;
            value["target"] = json!({"type":"auto","targetId":"t"});
            let error = serde_json::from_value::<WriteArgs>(value)
                .unwrap()
                .validate()
                .unwrap_err();
            assert_eq!(error.details.unwrap()[0].field, "value");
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
