use super::value::value_of;
use vault_contracts::{
    credentials::{CredentialGroup, EntryDetail},
    errors::Result,
    ports::repository::CredentialReader,
    write::{Handle, Selection},
};

fn group(id: &str, password: &str, token: &str) -> CredentialGroup {
    CredentialGroup {
        id: id.into(),
        environment: id.into(),
        account: format!("{id}-user"),
        password: password.into(),
        token: token.into(),
    }
}

/// The value the reference spelling names: a group, an address and a field.
fn referenced(
    entry: &EntryDetail,
    group_id: Option<&str>,
    service_id: Option<&str>,
    field: &str,
) -> Result<String> {
    value_of(
        entry,
        &Selection {
            entry_id: entry.summary.id.clone(),
            group_id: group_id.map(str::to_owned),
            service_id: service_id.map(str::to_owned),
            field: field.to_owned(),
        },
    )
}

/// The value a handle names.
fn named(entry: &EntryDetail, handle: &str) -> Result<String> {
    value_of(
        entry,
        &Handle::parse(handle)
            .expect("a well formed handle")
            .selection(),
    )
}

/// An entry with two API addresses, a database and two groups.
struct ExampleCredential;
impl CredentialReader for ExampleCredential {
    fn get(&self, _: &str) -> Result<EntryDetail> {
        let summary = serde_json::from_value(serde_json::json!({
            "id":"example", "kind":"database", "title":"Example",
            "url":"https://example.invalid", "notes":"", "pinned":false, "createdAt":0, "updatedAt":0,
            "revision":1, "services":[
                {"id":"a", "protocol":"openai", "url":"https://example.com/a"},
                {"id":"b", "protocol":"anthropic", "url":"https://example.com/b"}
            ],
            "database":{"databaseType":"MySQL","host":"db.example.invalid","port":"3306","databaseName":"orcl"}
        }))
        .unwrap();
        Ok(EntryDetail {
            summary,
            groups: vec![
                group("prod", "", "synthetic-secret"),
                group("test", "test-password", "test-token"),
            ],
        })
    }
}

#[test]
fn multiple_endpoints_require_an_explicit_selection() {
    let entry = ExampleCredential.get("example").unwrap();
    assert!(referenced(&entry, None, None, "service_url").is_err());
    assert_eq!(
        referenced(&entry, None, Some("b"), "service_url").unwrap(),
        "https://example.com/b"
    );
}

#[test]
fn field_resolution_rejects_unknown_fields_and_missing_services() {
    let entry = ExampleCredential.get("example").unwrap();
    // 不支持的字段先报字段错，而不是先报凭据组没指定。
    let unknown = referenced(&entry, None, None, "unknown").unwrap_err();
    assert_eq!(unknown.code, "INVALID_INPUT");
    assert_eq!(unknown.details.unwrap()[0].field, "field");
    assert_eq!(
        referenced(&entry, None, Some("missing"), "service_url")
            .unwrap_err()
            .code,
        "SERVICE_NOT_FOUND"
    );
    assert_eq!(
        referenced(&entry, Some("prod"), None, "secret").unwrap(),
        "synthetic-secret"
    );
}

// 多组凭据时必须指定 groupId；secret 优先取密码，没有密码时取 Token；空字段报错而不是写出空值。
#[test]
fn multiple_groups_require_group_selection() {
    let entry = ExampleCredential.get("example").unwrap();
    let error = referenced(&entry, None, None, "password").unwrap_err();
    assert_eq!(error.code, "GROUP_REQUIRED");
    assert_eq!(
        referenced(&entry, Some("test"), None, "secret").unwrap(),
        "test-password"
    );
    assert_eq!(
        referenced(&entry, Some("test"), None, "token").unwrap(),
        "test-token"
    );
    assert_eq!(
        referenced(&entry, Some("prod"), None, "account").unwrap(),
        "prod-user"
    );
    let empty = referenced(&entry, Some("prod"), None, "password").unwrap_err();
    assert_eq!(empty.code, "FIELD_EMPTY");
    let missing = referenced(&entry, Some("nope"), None, "token").unwrap_err();
    assert_eq!(missing.code, "GROUP_NOT_FOUND");
}

// 句柄和引用式是同一个解析：同一个值、同样的报错。条目自己的字段不带组，
// service_url 的中段是 API 地址；不是数据库的条目没有连接信息字段。
#[test]
fn a_handle_and_the_reference_name_the_same_value() {
    let entry = ExampleCredential.get("example").unwrap();
    for (handle, group_id, service_id, field) in [
        ("vault:example.prod.secret", Some("prod"), None, "secret"),
        (
            "vault:example.test.password",
            Some("test"),
            None,
            "password",
        ),
        ("vault:example.test.account", Some("test"), None, "account"),
        (
            "vault:example.b.service_url",
            None,
            Some("b"),
            "service_url",
        ),
    ] {
        assert_eq!(
            named(&entry, handle).unwrap(),
            referenced(&entry, group_id, service_id, field).unwrap(),
            "{handle}"
        );
    }
    for (handle, expected) in [
        ("vault:example.url", "https://example.invalid"),
        ("vault:example.host", "db.example.invalid"),
        ("vault:example.port", "3306"),
        ("vault:example.database_name", "orcl"),
        ("vault:example.database_type", "MySQL"),
        // 条目级字段带上了组，组不被理会。
        ("vault:example.prod.host", "db.example.invalid"),
    ] {
        assert_eq!(named(&entry, handle).unwrap(), expected, "{handle}");
    }
    assert_eq!(
        named(&entry, "vault:example.service_url").unwrap_err().code,
        "SERVICE_REQUIRED"
    );
    assert_eq!(
        named(&entry, "vault:example.nope.secret").unwrap_err().code,
        "GROUP_NOT_FOUND"
    );
    assert_eq!(
        named(&entry, "vault:example.test.nope").unwrap_err().code,
        "INVALID_INPUT"
    );

    let site = SiteCredential.get("site").unwrap();
    let error = named(&site, "vault:site.host").unwrap_err();
    assert_eq!(error.code, "INVALID_INPUT");
    assert_eq!(
        error.details.unwrap()[0].reason,
        "只有数据库凭据有连接信息字段。"
    );
    // basic 是账号冒号密钥的 base64；没有密码的组取 token。
    assert_eq!(
        named(&entry, "vault:example.prod.basic").unwrap(),
        base64::engine::general_purpose::STANDARD.encode("prod-user:synthetic-secret")
    );
}

// ---- 方案 2：密码、token 只由 vault 自己注入 ----

use crate::command::CommandSpec;
use crate::inject::Injector;
use base64::Engine;
use std::collections::BTreeMap;

fn execute(injector: Injector, spec: CommandSpec) -> Result<serde_json::Value> {
    crate::command::execute(injector, spec, None)
}

/// The injector of a write whose `credentialId` names `entry` with `field`,
/// and that uses no handle.
fn single_with(entry: EntryDetail, field: &str) -> Injector {
    Injector::command(
        vec![entry],
        Some(Selection {
            entry_id: "site".into(),
            group_id: None,
            service_id: None,
            field: field.into(),
        }),
        &[],
    )
}

fn single(entry: EntryDetail) -> Injector {
    single_with(entry, "password")
}

/// A fresh copy of the site credential, for each injector that consumes one.
fn site() -> EntryDetail {
    SiteCredential.get("site").unwrap()
}

/// One group with a synthetic password and token.
struct SiteCredential;
impl CredentialReader for SiteCredential {
    fn get(&self, _: &str) -> Result<EntryDetail> {
        let summary = serde_json::from_value(serde_json::json!({
            "id":"site", "kind":"password", "title":"Site",
            "url":"", "notes":"", "pinned":false, "createdAt":0, "updatedAt":0,
            "revision":1, "services":[]
        }))
        .unwrap();
        Ok(EntryDetail {
            summary,
            groups: vec![group("prod", "p@ss \"w0rd\"/+", "tok-123456")],
        })
    }
}

/// A shell line run by the platform's own shell.
fn shell(line: &str) -> Vec<String> {
    if cfg!(windows) {
        vec!["cmd".into(), "/d".into(), "/c".into(), line.into()]
    } else {
        vec!["sh".into(), "-c".into(), line.into()]
    }
}

fn spec(command: Vec<String>) -> CommandSpec {
    CommandSpec {
        command,
        cwd: None,
        env: BTreeMap::new(),
        stdin: None,
        timeout_seconds: None,
    }
}

#[test]
fn placeholders_render_with_filters() {
    let mut injector = single(site());
    let body = injector
        .render(r#"{"user":"{{account}}","pass":"{{password|json}}","x":"{{other}}"}"#)
        .unwrap();
    assert_eq!(
        body.as_str(),
        r#"{"user":"prod-user","pass":"p@ss \"w0rd\"/+","x":"{{other}}"}"#
    );
    assert!(!injector.render("{{basic}}").unwrap().contains("p@ss"));
    assert!(
        !injector
            .render("{{password|url}}")
            .unwrap()
            .contains("p@ss")
    );
    assert_eq!(
        injector.render("{{password|rot13}}").unwrap_err().code,
        "INVALID_INPUT"
    );
    // {{credential}} 就是这次写入给出的 field。
    assert_eq!(
        injector.render("[{{credential}}]").unwrap().as_str(),
        "[p@ss \"w0rd\"/+]"
    );
}

#[test]
fn output_masks_every_form_of_a_secret() {
    let mut injector = single(site());
    injector.prime();
    let secret = "p@ss \"w0rd\"/+";
    let b64 = base64::engine::general_purpose::STANDARD.encode(secret);
    let hex: String = secret.bytes().map(|b| format!("{b:02x}")).collect();
    let echoed = format!(
        "{secret} {b64} {hex} {} p%40ss%20%22w0rd%22%2F%2B prod-user tok-123456",
        hex.to_uppercase()
    );
    let masked = injector.mask_output(echoed.as_bytes(), false);
    assert_eq!(masked, "*** *** *** *** *** prod-user ***");
    // 截断在半个密码处：尾巴丢掉，不漏出前缀。
    let cut = injector.mask_output(b"done tok-12", true);
    assert_eq!(cut, "done ");
}

#[test]
fn command_gets_secret_in_env_args_and_stdin_and_output_is_masked() {
    let entry = SiteCredential.get("site").unwrap();
    // 占位符可以写在参数里（这里是整行命令）、环境变量值里和标准输入里。
    let command = shell(if cfg!(windows) {
        "echo env=%VAULT_T% arg={{token}} & more"
    } else {
        "echo env=$VAULT_T arg={{token}}; cat"
    });
    let mut spec = spec(command);
    spec.env.insert("VAULT_T".into(), "{{token}}".into());
    spec.stdin = Some("in={{token}} who={{account}}\n".into());
    let result = execute(single(entry), spec).unwrap();
    assert_eq!(result["status"], "command_finished");
    assert_eq!(result["exitCode"], 0);
    let stdout = result["stdout"].as_str().unwrap();
    assert!(!stdout.contains("tok-123456"), "{stdout}");
    assert!(stdout.contains("env=*** arg=***"), "{stdout}");
    assert!(stdout.contains("in=*** who=prod-user"), "{stdout}");
}

#[test]
fn command_credential_placeholder_uses_the_field() {
    let entry = SiteCredential.get("site").unwrap();
    let mut spec = spec(shell(if cfg!(windows) {
        "echo [%VAULT_C%]"
    } else {
        "echo [$VAULT_C]"
    }));
    spec.env.insert("VAULT_C".into(), "{{credential}}".into());
    let result = execute(single_with(entry, "token"), spec).unwrap();
    assert!(result["stdout"].as_str().unwrap().contains("[***]"));
}

#[test]
fn command_is_stopped_at_the_timeout() {
    let entry = SiteCredential.get("site").unwrap();
    let command = if cfg!(windows) {
        vec!["ping".into(), "-n".into(), "30".into(), "127.0.0.1".into()]
    } else {
        vec!["sleep".into(), "30".into()]
    };
    let mut spec = spec(command);
    spec.timeout_seconds = Some(1);
    let result = execute(single(entry), spec).unwrap();
    assert_eq!(result["timedOut"], true);
    assert!(result["elapsedMs"].as_u64().unwrap() < 10_000);
}

#[test]
fn command_input_is_checked() {
    let missing = execute(
        single(site()),
        spec(vec!["no-such-program-vault-test".into()]),
    )
    .unwrap_err();
    assert_eq!(missing.code, "COMMAND_NOT_FOUND");
    let empty = execute(single(site()), spec(vec![])).unwrap_err();
    assert_eq!(empty.code, "INVALID_INPUT");
    let mut relative = spec(shell("echo x"));
    relative.cwd = Some("relative/dir".into());
    assert_eq!(
        execute(single(site()), relative).unwrap_err().code,
        "INVALID_INPUT"
    );
    let mut bad_env = spec(shell("echo x"));
    bad_env.env.insert("A=B".into(), "x".into());
    assert_eq!(
        execute(single(site()), bad_env).unwrap_err().code,
        "INVALID_INPUT"
    );
}

/// Records what the command step does with an askpass channel.
struct FakeAskpass {
    bound: std::sync::Arc<std::sync::atomic::AtomicU32>,
}
impl vault_contracts::filling::AskpassSession for FakeAskpass {
    fn env(&self) -> Vec<(String, String)> {
        vec![
            ("VAULT_FAKE_ASKPASS".into(), "from-vault".into()),
            ("VAULT_CALLER_WINS".into(), "from-vault".into()),
        ]
    }
    fn bind(&self, process_id: u32) {
        self.bound
            .store(process_id, std::sync::atomic::Ordering::SeqCst);
    }
    fn answered(&self) -> usize {
        2
    }
}

#[test]
fn command_attaches_askpass_and_reports_answers() {
    let bound = std::sync::Arc::new(std::sync::atomic::AtomicU32::new(0));
    let mut spec = spec(shell(if cfg!(windows) {
        "echo [%VAULT_FAKE_ASKPASS%] [%VAULT_CALLER_WINS%]"
    } else {
        "echo [$VAULT_FAKE_ASKPASS] [$VAULT_CALLER_WINS]"
    }));
    spec.env
        .insert("VAULT_CALLER_WINS".into(), "from-caller".into());
    let result = crate::command::execute(
        single(site()),
        spec,
        Some(Box::new(FakeAskpass {
            bound: bound.clone(),
        })),
    )
    .unwrap();
    let stdout = result["stdout"].as_str().unwrap();
    assert!(stdout.contains("[from-vault] [from-caller]"), "{stdout}");
    assert_ne!(bound.load(std::sync::atomic::Ordering::SeqCst), 0);
    assert_eq!(result["askpassAnswered"], 2);
    // 没有 askpass 时不出现这个字段。
    let plain = execute(single(site()), spec_echo()).unwrap();
    assert!(plain.get("askpassAnswered").is_none());
}

fn spec_echo() -> CommandSpec {
    spec(shell("echo x"))
}

// ---- 句柄：一条命令用到多个条目的凭据 ----

/// Two entries whose groups hold different synthetic secrets.
struct SeveralCredentials;
impl CredentialReader for SeveralCredentials {
    fn get(&self, id: &str) -> Result<EntryDetail> {
        let summary = serde_json::from_value(serde_json::json!({
            "id":id,"kind":"api","title":id,"url":"","notes":"","pinned":false,
            "createdAt":0,"updatedAt":0,"revision":1,"services":[]
        }))
        .unwrap();
        let groups = match id {
            "a" => vec![group("default", "", "token-of-a")],
            "b" => vec![
                group("prod", "pass-of-b-prod", ""),
                group("test", "pass-of-b-test", "token-of-b-test"),
            ],
            _ => {
                return Err(vault_contracts::errors::AppError::new(
                    "NOT_FOUND",
                    "条目不存在。",
                ));
            }
        };
        Ok(EntryDetail { summary, groups })
    }
}

/// What a handle names, as the write hands it to the injector.
fn handle(entry: &str, scope: &str, field: &str) -> Selection {
    Handle::parse(&format!("vault:{entry}.{scope}.{field}"))
        .unwrap()
        .selection()
}

// 句柄各自指向自己的条目和凭据组，一条命令可以混用；输出里用到的密钥全部打码。
#[test]
fn handles_name_credentials_of_several_entries_and_output_masks_them_all() {
    // Entries come in the order the write loads them: each handle's, in order of first use.
    let mut injector = Injector::command(
        vec![
            SeveralCredentials.get("a").unwrap(),
            SeveralCredentials.get("b").unwrap(),
        ],
        None,
        &[
            handle("a", "default", "token"),
            handle("b", "test", "password"),
        ],
    );
    let b64 = |text: &str| base64::engine::general_purpose::STANDARD.encode(text);
    assert_eq!(
        injector
            .render("{{vault:a.default.token}} {{vault:b.test.password|base64}} {{vault:b.test.account}} {{vault:b.test.basic}}")
            .unwrap()
            .as_str(),
        format!(
            "token-of-a {} test-user {}",
            b64("pass-of-b-test"),
            b64("test-user:pass-of-b-test")
        )
    );

    let mut spec = spec(shell(if cfg!(windows) {
        "echo [%VAULT_A%] [%VAULT_B%] token-of-a pass-of-b-test"
    } else {
        "echo [$VAULT_A] [$VAULT_B] token-of-a pass-of-b-test"
    }));
    spec.env
        .insert("VAULT_A".into(), "{{vault:a.default.token}}".into());
    spec.env
        .insert("VAULT_B".into(), "{{vault:b.test.password}}".into());
    let stdout = execute(injector, spec).unwrap()["stdout"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(stdout.contains("[***] [***] *** ***"), "{stdout}");
}

// 条目自己的字段也能用句柄写进命令：地址和账号不是密钥，输出里不打码；basic 是密钥，打码。
#[test]
fn handles_name_the_entry_fields_of_a_command() {
    let mut injector = Injector::command(
        vec![ExampleCredential.get("example").unwrap()],
        None,
        &[
            handle("example", "b", "service_url"),
            handle("example", "prod", "basic"),
        ],
    );
    let basic = base64::engine::general_purpose::STANDARD.encode("prod-user:synthetic-secret");
    assert_eq!(
        injector
            .render("{{vault:example.b.service_url}} {{vault:example.host}} {{vault:example.url}} {{vault:example.test.account}}")
            .unwrap()
            .as_str(),
        "https://example.com/b db.example.invalid https://example.invalid test-user"
    );
    assert_eq!(
        injector
            .render("{{vault:example.prod.basic}}")
            .unwrap()
            .as_str(),
        basic
    );
    assert_eq!(
        injector.mask_output(format!("{basic} db.example.invalid").as_bytes(), false),
        "*** db.example.invalid"
    );
}

// 不带 credentialId 时短占位符无物可指：报错而不是写出空值；格式不对的句柄同样报错，不当作文本交给程序。
#[test]
fn short_placeholders_need_the_credential_entry_and_broken_handles_are_refused() {
    let mut injector = Injector::command(
        vec![SeveralCredentials.get("a").unwrap()],
        None,
        &[handle("a", "default", "token")],
    );
    for template in ["{{password}}", "{{credential}}"] {
        let error = injector.render(template).unwrap_err();
        assert_eq!(error.code, "INVALID_INPUT", "{template}");
        assert_eq!(error.details.unwrap()[0].field, "placeholder");
    }
    // 凭据组的字段不能省掉组。
    for template in [
        "{{vault:a.default}}",
        "{{vault:a.password}}",
        "{{Vault:a.default.token}}",
    ] {
        let error = injector.render(template).unwrap_err();
        assert_eq!(error.code, "INVALID_INPUT", "{template}");
        assert_eq!(error.details.unwrap()[0].field, "placeholder", "{template}");
    }
    assert_eq!(
        injector.render("{{vault:a.nope.token}}").unwrap_err().code,
        "GROUP_NOT_FOUND"
    );
    assert_eq!(
        injector
            .render("{{vault:a.default.password}}")
            .unwrap_err()
            .code,
        "FIELD_EMPTY"
    );
    // 不像句柄的 {{...}} 原样保留。
    assert_eq!(
        injector.render("{{vault.default.token}}").unwrap().as_str(),
        "{{vault.default.token}}"
    );
}

// 带 credentialId 时短占位符指向它那一组，句柄照常指向各自的条目，两者可以在一条命令里混用。
#[test]
fn short_placeholders_and_handles_are_mixed_when_a_credential_entry_is_given() {
    // The write lists the entry of credentialId first; askpass follows the same order.
    let mut injector = Injector::command(
        vec![
            SeveralCredentials.get("b").unwrap(),
            SeveralCredentials.get("a").unwrap(),
        ],
        Some(handle("b", "test", "password")),
        &[handle("a", "default", "token")],
    );
    assert_eq!(
        injector.targets().collect::<Vec<_>>(),
        vec![
            &(0, Some("test".to_string())),
            &(1, Some("default".to_string())),
        ]
    );
    assert_eq!(
        injector
            .render("{{password}} {{vault:a.default.token}} {{account}} {{credential}}")
            .unwrap()
            .as_str(),
        "pass-of-b-test token-of-a test-user pass-of-b-test"
    );
}
