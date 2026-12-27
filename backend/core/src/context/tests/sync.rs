//! Remote sync between two vaults through an in-memory remote.
use super::settings_mcp::FakePlatform;
use super::*;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};
use vault_contracts::ports::sync::{RemoteObject, RemoteState, RemoteStore, RemoteStoreFactory};
use vault_contracts::sync::ResolvedTarget;
use vault_contracts::write::Handle;

const PASSPHRASE: &str = "correct horse battery";

/// One remote file shared by every device in a test.
#[derive(Default)]
struct Remote {
    file: Mutex<Option<(Vec<u8>, u64)>>,
    /// Writes to refuse as if another device had just written.
    refuse: AtomicUsize,
    /// Times a store was opened, i.e. a credential was resolved for the network.
    opened: AtomicUsize,
    /// Each store as it was opened: the kind of target, the name it logs in
    /// as and the secret, exactly as resolved from the vault.
    logins: Mutex<Vec<[String; 3]>>,
}
impl Remote {
    fn bytes(&self) -> Option<Vec<u8>> {
        self.file.lock().unwrap().as_ref().map(|(b, _)| b.clone())
    }
    fn last_login(&self) -> [String; 3] {
        self.logins.lock().unwrap().last().cloned().unwrap()
    }
}
struct Store(Arc<Remote>);
impl RemoteStore for Store {
    fn read(&self) -> Result<Option<RemoteObject>> {
        Ok(self
            .0
            .file
            .lock()
            .unwrap()
            .as_ref()
            .map(|(bytes, v)| RemoteObject {
                bytes: bytes.clone(),
                version: v.to_string(),
            }))
    }
    fn write(&self, bytes: &[u8], expected: Option<&str>) -> Result<String> {
        let mut file = self.0.file.lock().unwrap();
        let current = file.as_ref().map(|(_, v)| v.to_string());
        // Writes are serialized by the file lock above.
        let refused = self.0.refuse.load(Ordering::SeqCst) > 0;
        if refused {
            self.0.refuse.fetch_sub(1, Ordering::SeqCst);
        }
        if refused || current.as_deref() != expected {
            return Err(AppError::new("SYNC_REMOTE_CHANGED", "changed"));
        }
        let version = file.as_ref().map_or(1, |(_, v)| v + 1);
        *file = Some((bytes.to_vec(), version));
        Ok(version.to_string())
    }
    fn prepare(&self, _: bool) -> Result<RemoteState> {
        Ok(RemoteState {
            exists: self.0.file.lock().unwrap().is_some(),
            created: false,
        })
    }
}
struct Stores(Arc<Remote>);
impl RemoteStoreFactory for Stores {
    fn open(&self, target: &ResolvedTarget) -> Result<Box<dyn RemoteStore>> {
        self.0.opened.fetch_add(1, Ordering::SeqCst);
        let kind = match target {
            ResolvedTarget::Folder { .. } => return Ok(Box::new(Store(self.0.clone()))),
            ResolvedTarget::Webdav { .. } => "webdav",
            ResolvedTarget::Github { .. } => "github",
        };
        let (name, secret) = match target {
            ResolvedTarget::Webdav {
                username, password, ..
            } => (username.clone(), password.to_string()),
            ResolvedTarget::Github {
                owner, repo, token, ..
            } => (format!("{owner}/{repo}"), token.to_string()),
            _ => unreachable!(),
        };
        self.0
            .logins
            .lock()
            .unwrap()
            .push([kind.to_owned(), name, secret]);
        Ok(Box::new(Store(self.0.clone())))
    }
}

struct Device {
    _dir: tempfile::TempDir,
    session: Arc<CoreSession>,
}
fn device(remote: &Arc<Remote>) -> Device {
    let dir = tempfile::tempdir().unwrap();
    let session = assemble(
        Arc::new(vault_storage::Vault::open(dir.path()).unwrap()),
        Arc::new(FakePlatform::default()),
        Arc::new(Stores(remote.clone())),
        false,
    )
    .unwrap();
    Device { _dir: dir, session }
}

/// Folder targets are only checked for an absolute path; the fake store
/// ignores where they point.
fn target() -> Value {
    json!({"kind": "folder", "directory": std::env::temp_dir()})
}

fn configure(session: &CoreSession, passphrase: &str) -> Result<Value> {
    session.invoke(
        "sync.configure",
        json!({"target": target(), "passphrase": passphrase, "deviceName": "PC"}),
    )
}

fn titles(session: &CoreSession) -> Vec<String> {
    let mut titles: Vec<String> = session
        .service
        .storage
        .list("", None)
        .unwrap()
        .into_iter()
        .map(|e| e.title)
        .collect();
    titles.sort();
    titles
}

fn rename(session: &CoreSession, title: &str, to: &str) {
    let entry = session
        .service
        .storage
        .list("", None)
        .unwrap()
        .into_iter()
        .find(|e| e.title == title)
        .unwrap();
    let patch = serde_json::from_value(
        json!({"id": entry.id, "expectedRevision": entry.revision, "title": to}),
    )
    .unwrap();
    session.execute(Operation::Update(vec![patch])).unwrap();
}

#[test]
fn edits_deletes_and_new_entries_reach_the_other_device() {
    let remote = Arc::new(Remote::default());
    let (a, b) = (device(&remote), device(&remote));
    create(&a.session, "alpha");
    let status = configure(&a.session, PASSPHRASE).unwrap();
    assert_eq!(status["configured"], true);
    assert_eq!(status["lastOutcome"]["pushed"], 1);

    // An empty vault joining restores the remote without asking.
    let status = configure(&b.session, PASSPHRASE).unwrap();
    assert_eq!(status["firstJoin"], false);
    assert_eq!(titles(&b.session), ["alpha"]);

    rename(&b.session, "alpha", "alpha-2");
    create(&b.session, "beta");
    b.session.invoke("sync.run", json!({})).unwrap();
    a.session.invoke("sync.run", json!({})).unwrap();
    assert_eq!(titles(&a.session), ["alpha-2", "beta"]);

    // Moving to the trash travels too.
    let beta = a
        .session
        .service
        .storage
        .list("beta", None)
        .unwrap()
        .remove(0);
    a.session
        .execute(Operation::Delete(vec![EntryVersion {
            id: beta.id,
            expected_revision: beta.revision,
        }]))
        .unwrap();
    a.session.invoke("sync.run", json!({})).unwrap();
    b.session.invoke("sync.run", json!({})).unwrap();
    assert_eq!(titles(&b.session), ["alpha-2"]);
    assert_eq!(b.session.service.storage.list_trash().unwrap().len(), 1);
}

#[test]
fn wrong_passphrase_restores_nothing_and_saves_nothing() {
    let remote = Arc::new(Remote::default());
    let (a, b) = (device(&remote), device(&remote));
    create(&a.session, "alpha");
    configure(&a.session, PASSPHRASE).unwrap();
    let before = remote.bytes();

    let error = configure(&b.session, "wrong").unwrap_err();
    assert_eq!(error.code, "SYNC_PASSPHRASE");
    assert!(titles(&b.session).is_empty());
    assert_eq!(
        b.session.invoke("sync.status", json!({})).unwrap()["configured"],
        false
    );
    assert_eq!(remote.bytes(), before);
}

#[test]
fn first_join_with_data_on_both_sides_waits_for_the_users_choice() {
    let remote = Arc::new(Remote::default());
    let (a, b) = (device(&remote), device(&remote));
    create(&a.session, "alpha");
    configure(&a.session, PASSPHRASE).unwrap();
    create(&b.session, "beta");
    let before = remote.bytes();

    let status = configure(&b.session, PASSPHRASE).unwrap();
    assert_eq!(status["firstJoin"], true);
    assert_eq!(status["conflicts"].as_array().unwrap().len(), 2);
    assert_eq!(titles(&b.session), ["beta"]);
    assert_eq!(remote.bytes(), before);

    let status = b
        .session
        .invoke("sync.resolve", json!({"choice": "twoWay"}))
        .unwrap();
    assert_eq!(status["firstJoin"], false);
    assert_eq!(titles(&b.session), ["alpha", "beta"]);
    a.session.invoke("sync.run", json!({})).unwrap();
    assert_eq!(titles(&a.session), ["alpha", "beta"]);
}

#[test]
fn same_entry_changed_on_both_sides_is_held_until_resolved() {
    let remote = Arc::new(Remote::default());
    let (a, b) = (device(&remote), device(&remote));
    create(&a.session, "alpha");
    create(&a.session, "other");
    configure(&a.session, PASSPHRASE).unwrap();
    configure(&b.session, PASSPHRASE).unwrap();

    rename(&a.session, "alpha", "from-a");
    rename(&a.session, "other", "other-a");
    a.session.invoke("sync.run", json!({})).unwrap();
    rename(&b.session, "alpha", "from-b");
    let status = b.session.invoke("sync.run", json!({})).unwrap();
    // The untouched-elsewhere change still came through; the conflict waits.
    assert_eq!(status["conflicts"].as_array().unwrap().len(), 1);
    assert_eq!(status["lastOutcome"]["conflicts"], 1);
    assert_eq!(titles(&b.session), ["from-b", "other-a"]);

    b.session
        .invoke("sync.resolve", json!({"choice": "localWins"}))
        .unwrap();
    a.session.invoke("sync.run", json!({})).unwrap();
    assert_eq!(titles(&a.session), ["from-b", "other-a"]);
    let status = b.session.invoke("sync.status", json!({})).unwrap();
    assert!(status["conflicts"].as_array().unwrap().is_empty());
}

#[test]
fn a_busy_remote_is_retried_then_reported() {
    let remote = Arc::new(Remote::default());
    let a = device(&remote);
    create(&a.session, "alpha");
    configure(&a.session, PASSPHRASE).unwrap();

    create(&a.session, "beta");
    remote.refuse.store(3, Ordering::SeqCst);
    a.session.invoke("sync.run", json!({})).unwrap();

    create(&a.session, "gamma");
    remote.refuse.store(4, Ordering::SeqCst);
    let error = a.session.invoke("sync.run", json!({})).unwrap_err();
    assert_eq!(error.code, "SYNC_REMOTE_CHANGED");
    let status = a.session.invoke("sync.status", json!({})).unwrap();
    assert_eq!(status["error"]["code"], "SYNC_REMOTE_CHANGED");
    // Nothing was lost: the next run pushes it.
    a.session.invoke("sync.run", json!({})).unwrap();
    let b = device(&remote);
    configure(&b.session, PASSPHRASE).unwrap();
    assert_eq!(titles(&b.session), ["alpha", "beta", "gamma"]);
}

/// An entry whose two groups hold what a remote logs in with: an account with
/// a password, and a token.
fn sync_source(session: &CoreSession) -> EntrySummary {
    session
        .call::<Vec<EntrySummary>>(Operation::Create(vec![serde_json::from_value(
            json!({
                "kind": "api", "title": "Sync source",
                "services": [{"protocol": "custom", "url": "https://example.invalid"}],
                "groups": [
                    {"environment": "prod", "account": "dav-user", "password": "FAKE_SYNC_PASSWORD_1"},
                    {"environment": "prod", "account": "git-user", "token": "FAKE_SYNC_TOKEN_1"}
                ]
            }),
        )
        .unwrap()]))
        .unwrap()
        .remove(0)
}

/// The field an error names first, as the caller corrects it.
fn field_of(error: &AppError) -> String {
    error
        .details
        .as_deref()
        .unwrap_or_default()
        .first()
        .map(|issue| issue.field.clone())
        .unwrap_or_default()
}

#[test]
fn a_target_names_its_secret_by_handle_and_the_store_gets_that_value() {
    let remote = Arc::new(Remote::default());
    let a = device(&remote);
    let entry = sync_source(&a.session);
    let (login, pat) = (&entry.groups[0], &entry.groups[1]);
    assert_eq!(
        (login.account.as_str(), pat.account.as_str()),
        ("dav-user", "git-user")
    );
    let handle = |group: &str, field: &str| Handle::placeholder(&entry.id, group, field);

    // WebDAV: the password the handle names and the account of its group.
    let status = a
        .session
        .invoke(
            "sync.configure",
            json!({
                "target": {
                    "kind": "webdav", "url": "https://dav.example.com",
                    "credential": handle(&login.id, "password")
                },
                "passphrase": PASSPHRASE,
            }),
        )
        .unwrap();
    assert_eq!(status["configured"], true);
    assert_eq!(
        status["target"]["credential"],
        handle(&login.id, "password")
    );
    // The entry is shown by its display name, which for a site is its host.
    assert_eq!(status["credentialName"], "example.invalid");
    assert_eq!(
        remote.last_login(),
        ["webdav", "dav-user", "FAKE_SYNC_PASSWORD_1"].map(str::to_owned)
    );

    // GitHub: the token of the other group, by its own handle.
    let status = a
        .session
        .invoke(
            "sync.configure",
            json!({
                "target": {
                    "kind": "github", "owner": "o", "repo": "r",
                    "token": handle(&pat.id, "token")
                },
                "passphrase": PASSPHRASE,
            }),
        )
        .unwrap();
    assert_eq!(status["target"]["token"], handle(&pat.id, "token"));
    assert_eq!(
        remote.last_login(),
        ["github", "o/r", "FAKE_SYNC_TOKEN_1"].map(str::to_owned)
    );
    // The status shows the handle, never a value.
    assert!(!status.to_string().contains("FAKE_SYNC"));

    // A rotated token is in use by the next run: the handle is read every time.
    let current = a
        .session
        .service
        .storage
        .list("", None)
        .unwrap()
        .into_iter()
        .find(|e| e.id == entry.id)
        .unwrap();
    let patch = serde_json::from_value(json!({
        "id": current.id, "expectedRevision": current.revision,
        "groups": [{"id": pat.id, "token": "FAKE_SYNC_TOKEN_2"}]
    }))
    .unwrap();
    a.session.execute(Operation::Update(vec![patch])).unwrap();
    a.session.invoke("sync.run", json!({})).unwrap();
    assert_eq!(
        remote.last_login(),
        ["github", "o/r", "FAKE_SYNC_TOKEN_2"].map(str::to_owned)
    );

    // `secret` is read as anywhere else: the password of a group that has one.
    a.session
        .invoke(
            "sync.configure",
            json!({
                "target": {
                    "kind": "github", "owner": "o", "repo": "r",
                    "token": handle(&login.id, "secret")
                },
                "passphrase": PASSPHRASE,
            }),
        )
        .unwrap();
    assert_eq!(
        remote.last_login(),
        ["github", "o/r", "FAKE_SYNC_PASSWORD_1"].map(str::to_owned)
    );

    // The MCP status names neither the entry nor the handle: a permission
    // rule may hide the entry.
    allow_settings(&a.session);
    let view = a
        .session
        .mcp_session()
        .invoke("sync.mcpRun", json!({}))
        .unwrap();
    assert_eq!(view["configured"], true);
    assert!(view.get("target").is_none());
    assert!(view.get("credentialName").is_none());
    assert!(!view.to_string().contains("FAKE_SYNC"));
}

#[test]
fn a_remote_secret_must_be_one_handle_of_a_groups_password_token_or_secret() {
    let remote = Arc::new(Remote::default());
    let a = device(&remote);
    let entry = sync_source(&a.session);
    let login = &entry.groups[0];
    let placeholder = |field: &str| Handle::placeholder(&entry.id, &login.id, field);
    for (named, handle) in [
        ("no field", format!("{{{{vault:{}}}}}", entry.id)),
        (
            "a field of the entry",
            format!("{{{{vault:{}.url}}}}", entry.id),
        ),
        ("the account", placeholder("account")),
        ("a basic pair", placeholder("basic")),
        (
            "a filter",
            format!("{{{{vault:{}.{}.token|base64}}}}", entry.id, login.id),
        ),
        ("a retired short name", "{{token}}".to_string()),
        ("a bare entry id", entry.id.clone()),
    ] {
        let target = json!({
            "kind": "webdav", "url": "https://dav.example.com", "credential": handle
        });
        let error = a
            .session
            .invoke(
                "sync.configure",
                json!({"target": target, "passphrase": PASSPHRASE}),
            )
            .unwrap_err();
        assert_eq!(error.code, "INVALID_INPUT", "{named}");
        assert_eq!(field_of(&error), "credential", "{named}");
        let error = a
            .session
            .invoke("sync.test", json!({"target": target}))
            .unwrap_err();
        assert_eq!(error.code, "INVALID_INPUT", "{named}");
    }
    // GitHub corrects the field it names.
    let error = a
        .session
        .invoke(
            "sync.configure",
            json!({
                "target": {"kind": "github", "owner": "o", "repo": "r", "token": "git-user"},
                "passphrase": PASSPHRASE,
            }),
        )
        .unwrap_err();
    assert_eq!(field_of(&error), "token");
    // The reference used before handles: an entry id with its group id.
    let error = a
        .session
        .invoke(
            "sync.configure",
            json!({
                "target": {
                    "kind": "github", "owner": "o", "repo": "r",
                    "token": {"credentialId": entry.id, "groupId": login.id}
                },
                "passphrase": PASSPHRASE,
            }),
        )
        .unwrap_err();
    assert_eq!(error.code, "INVALID_INPUT");
    // Nothing was read, nothing reached the remote and nothing was saved.
    assert_eq!(remote.opened.load(Ordering::SeqCst), 0);
    assert_eq!(
        a.session.invoke("sync.status", json!({})).unwrap()["configured"],
        false
    );
}

#[test]
fn a_handle_that_names_no_stored_secret_is_refused_and_nothing_is_saved() {
    let remote = Arc::new(Remote::default());
    let a = device(&remote);
    let entry = sync_source(&a.session);
    let login = &entry.groups[0];
    for (named, handle) in [
        (
            "another entry",
            Handle::placeholder(&uuid::Uuid::new_v4().to_string(), &login.id, "password"),
        ),
        (
            "a field the group lacks",
            Handle::placeholder(&entry.id, &login.id, "token"),
        ),
        (
            "a group the entry lacks",
            Handle::placeholder(&entry.id, "another-group", "password"),
        ),
    ] {
        let error = a
            .session
            .invoke(
                "sync.configure",
                json!({
                    "target": {
                        "kind": "webdav", "url": "https://dav.example.com",
                        "credential": handle
                    },
                    "passphrase": PASSPHRASE,
                }),
            )
            .unwrap_err();
        assert_eq!(error.code, "SYNC_CREDENTIAL_MISSING", "{named}");
    }
    // An entry in the trash no longer supplies its secret.
    a.session
        .execute(Operation::Delete(vec![EntryVersion {
            id: entry.id.clone(),
            expected_revision: entry.revision,
        }]))
        .unwrap();
    let error = a
        .session
        .invoke(
            "sync.configure",
            json!({
                "target": {
                    "kind": "webdav", "url": "https://dav.example.com",
                    "credential": Handle::placeholder(&entry.id, &login.id, "password")
                },
                "passphrase": PASSPHRASE,
            }),
        )
        .unwrap_err();
    assert_eq!(error.code, "SYNC_CREDENTIAL_MISSING");
    assert!(!format!("{error:?}").contains("FAKE_SYNC"));
    assert_eq!(remote.opened.load(Ordering::SeqCst), 0);
    assert_eq!(
        a.session.invoke("sync.status", json!({})).unwrap()["configured"],
        false
    );
}

#[test]
fn an_mcp_target_is_checked_before_the_desktop_is_asked() {
    let remote = Arc::new(Remote::default());
    let b = device(&remote);
    let entry = sync_source(&b.session);
    allow_settings(&b.session);
    let mcp = b.session.mcp_session();
    // A malformed handle is the caller's to fix: answered before anything
    // else, even while the desktop is closed. The user is never asked.
    let error = mcp
        .invoke(
            "settings.mcpUpdate",
            json!({"sync": {"target": {
                "kind": "github", "owner": "o", "repo": "r", "token": "{{token}}"
            }}}),
        )
        .unwrap_err();
    assert_eq!(error.code, "INVALID_INPUT");
    assert!(b.session.invoke("sync.pending", json!({})).unwrap()["pending"].is_null());
    assert_eq!(remote.opened.load(Ordering::SeqCst), 0);

    // A well-formed one waits for the desktop, then reaches it with the name
    // of the entry it uses.
    assert_eq!(
        mcp.invoke(
            "settings.mcpUpdate",
            json!({"sync": {"target": {
                "kind": "github", "owner": "o", "repo": "r",
                "token": Handle::placeholder(&entry.id, &entry.groups[1].id, "token")
            }}})
        )
        .unwrap_err()
        .code,
        "DESKTOP_OFFLINE"
    );
    go_online(&b.session);
    let handle = Handle::placeholder(&entry.id, &entry.groups[1].id, "token");
    let waiting = {
        let mcp = mcp.clone();
        std::thread::spawn(move || {
            mcp.invoke(
                "settings.mcpUpdate",
                json!({"sync": {"target": {
                    "kind": "github", "owner": "o", "repo": "r", "token": handle
                }}}),
            )
        })
    };
    let request = wait_for_request(&b.session);
    assert_eq!(request["credentialName"], "example.invalid");
    assert_eq!(
        request["location"],
        "github.com/o/r/vault/vault-sync.vaultsync"
    );
    // Nothing was read before the user answered.
    assert_eq!(remote.opened.load(Ordering::SeqCst), 0);
    b.session
        .invoke("sync.respond", json!({"id": request["id"], "cancel": true}))
        .unwrap();
    assert_eq!(waiting.join().unwrap().unwrap_err().code, "SYNC_CANCELLED");
}

fn allow_settings(session: &CoreSession) {
    let mut s = settings(session);
    s.mcp_permissions.settings = true;
    session.execute(Operation::SaveSettings(s)).unwrap();
}

fn go_online(session: &CoreSession) {
    session
        .bind_desktop_metadata(vault_contracts::desktop::DesktopMetadata {
            owner_window: 1,
            ..Default::default()
        })
        .unwrap();
}

fn wait_for_request(desktop: &CoreSession) -> Value {
    let until = Instant::now() + Duration::from_secs(10);
    loop {
        let value = desktop.invoke("sync.pending", json!({})).unwrap();
        if !value["pending"].is_null() {
            return value["pending"].clone();
        }
        assert!(Instant::now() < until, "desktop never saw the request");
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn mcp_target_change_waits_for_the_desktop_passphrase() {
    let remote = Arc::new(Remote::default());
    let (a, b) = (device(&remote), device(&remote));
    create(&a.session, "alpha");
    configure(&a.session, PASSPHRASE).unwrap();
    allow_settings(&b.session);
    let mcp = b.session.mcp_session();
    let patch = json!({"sync": {"target": target(), "intervalMinutes": 5}});

    assert_eq!(
        mcp.invoke("settings.mcpUpdate", patch.clone())
            .unwrap_err()
            .code,
        "DESKTOP_OFFLINE"
    );
    go_online(&b.session);
    assert_eq!(
        mcp.invoke(
            "settings.mcpUpdate",
            json!({"sync": {"target": target()}, "closeToTray": true})
        )
        .unwrap_err()
        .code,
        "INVALID_INPUT"
    );

    // The user refuses: nothing is saved.
    let opened = remote.opened.load(Ordering::SeqCst);
    let waiting = {
        let mcp = mcp.clone();
        let patch = patch.clone();
        std::thread::spawn(move || mcp.invoke("settings.mcpUpdate", patch))
    };
    let request = wait_for_request(&b.session);
    assert_eq!(request["kind"], "folder");
    // Nothing reached the remote before the user answered.
    assert_eq!(remote.opened.load(Ordering::SeqCst), opened);
    b.session
        .invoke("sync.respond", json!({"id": request["id"], "cancel": true}))
        .unwrap();
    assert_eq!(waiting.join().unwrap().unwrap_err().code, "SYNC_CANCELLED");
    assert_eq!(
        b.session.invoke("sync.status", json!({})).unwrap()["configured"],
        false
    );

    // A mistyped passphrase leaves the request open for another try.
    let waiting = {
        let mcp = mcp.clone();
        std::thread::spawn(move || mcp.invoke("settings.mcpUpdate", patch))
    };
    let request = wait_for_request(&b.session);
    let error = b
        .session
        .invoke(
            "sync.respond",
            json!({"id": request["id"], "passphrase": "wrong"}),
        )
        .unwrap_err();
    assert_eq!(error.code, "SYNC_PASSPHRASE");
    assert!(titles(&b.session).is_empty());
    let request = wait_for_request(&b.session);
    b.session
        .invoke(
            "sync.respond",
            json!({"id": request["id"], "passphrase": PASSPHRASE}),
        )
        .unwrap();
    let view = waiting.join().unwrap().unwrap();
    assert_eq!(view["sync"]["configured"], true);
    assert_eq!(view["sync"]["intervalMinutes"], 5);
    assert_eq!(titles(&b.session), ["alpha"]);
    assert!(!view.to_string().contains(PASSPHRASE));

    // Interval and device name change without asking; null stops syncing.
    let view = mcp
        .invoke(
            "settings.mcpUpdate",
            json!({"sync": {"intervalMinutes": 0, "deviceName": "Laptop"}}),
        )
        .unwrap();
    assert_eq!(view["sync"]["intervalMinutes"], 0);
    assert_eq!(view["sync"]["deviceName"], "Laptop");
    assert!(view["sync"].get("target").is_none());
    let status = mcp.invoke("sync.mcpRun", json!({})).unwrap();
    assert!(!status.to_string().contains(PASSPHRASE));
    // Stopping must not be mixed with other changes.
    assert_eq!(
        mcp.invoke(
            "settings.mcpUpdate",
            json!({"sync": {"enabled": false, "intervalMinutes": 5}})
        )
        .unwrap_err()
        .code,
        "INVALID_INPUT"
    );
    let view = mcp
        .invoke("settings.mcpUpdate", json!({"sync": {"enabled": false}}))
        .unwrap();
    assert_eq!(view["sync"]["configured"], false);
    assert_eq!(titles(&b.session), ["alpha"]);
    // `null` stops it too, for clients that send it.
    b.session
        .invoke(
            "sync.configure",
            json!({"target": target(), "passphrase": PASSPHRASE}),
        )
        .unwrap();
    let view = mcp
        .invoke("settings.mcpUpdate", json!({"sync": null}))
        .unwrap();
    assert_eq!(view["sync"]["configured"], false);
}

#[test]
fn desktop_sync_methods_are_closed_to_mcp() {
    let remote = Arc::new(Remote::default());
    let a = device(&remote);
    allow_settings(&a.session);
    let mcp = a.session.mcp_session();
    for (method, params) in [
        ("sync.status", json!({})),
        ("sync.credentials", json!({})),
        (
            "sync.configure",
            json!({"target": target(), "passphrase": "x"}),
        ),
        ("sync.test", json!({"target": target()})),
        ("sync.run", json!({})),
        ("sync.resolve", json!({"choice": "localWins"})),
        ("sync.disable", json!({})),
        ("sync.pending", json!({})),
        ("sync.respond", json!({"id": "x", "cancel": true})),
    ] {
        assert_eq!(
            mcp.invoke(method, params).unwrap_err().code,
            "PERMISSION_DENIED",
            "{method}"
        );
    }
    assert!(mcp.tool_allowed("sync_now").unwrap());
    assert_eq!(
        mcp.invoke("sync.mcpRun", json!({})).unwrap_err().code,
        "SYNC_NOT_CONFIGURED"
    );
}

/// An entry with one group that holds both a password and a token.
fn one_login(session: &CoreSession) -> EntrySummary {
    session
        .call::<Vec<EntrySummary>>(Operation::Create(vec![serde_json::from_value(
            json!({
                "kind": "api", "title": "One login",
                "services": [{"protocol": "custom", "url": "https://one.invalid"}],
                "groups": [{"account": "one-user", "password": "FAKE_SYNC_PASSWORD_3", "token": "FAKE_SYNC_TOKEN_3"}]
            }),
        )
        .unwrap()]))
        .unwrap()
        .remove(0)
}

fn saved(session: &CoreSession, name: &str) -> Value {
    serde_json::from_slice(&session.service.storage.sync_blob(name).unwrap().unwrap()).unwrap()
}

/// What the version before handles saved in place of a handle: the entry and
/// the optional group its secret was read from.
fn as_saved_before_handles(session: &CoreSession, field: &str, entry: &str, group: Option<&str>) {
    for name in ["config", "state"] {
        let mut blob = saved(session, name);
        let mut reference = json!({"credentialId": entry});
        if let Some(group) = group {
            reference["groupId"] = json!(group);
        }
        blob["target"][field] = reference;
        session
            .service
            .storage
            .store_sync_blob(name, Some(&serde_json::to_vec(&blob).unwrap()))
            .unwrap();
    }
}

#[test]
fn settings_saved_before_handles_are_brought_to_handles_when_the_program_starts() {
    let remote = Arc::new(Remote::default());
    let a = device(&remote);
    let both = sync_source(&a.session);
    let one = one_login(&a.session);
    let (login, pat) = (&both.groups[0], &both.groups[1]);
    let handle = Handle::placeholder;
    let github = json!({"owner": "o", "repo": "r"});
    let webdav = json!({"url": "https://dav.example.com"});
    for (named, kind, location, field, entry, group, expected, name, value) in [
        (
            "a token by its group",
            "github",
            github.clone(),
            "token",
            both.id.as_str(),
            Some(pat.id.as_str()),
            handle(&both.id, &pat.id, "token"),
            "o/r",
            "FAKE_SYNC_TOKEN_1",
        ),
        (
            "the password of a group without a token",
            "github",
            github.clone(),
            "token",
            both.id.as_str(),
            Some(login.id.as_str()),
            handle(&both.id, &login.id, "password"),
            "o/r",
            "FAKE_SYNC_PASSWORD_1",
        ),
        (
            "a WebDAV password by its group",
            "webdav",
            webdav.clone(),
            "credential",
            both.id.as_str(),
            Some(login.id.as_str()),
            handle(&both.id, &login.id, "password"),
            "dav-user",
            "FAKE_SYNC_PASSWORD_1",
        ),
        (
            "the token of the entry's only group, none named",
            "github",
            github.clone(),
            "token",
            one.id.as_str(),
            None,
            handle(&one.id, &one.groups[0].id, "token"),
            "o/r",
            "FAKE_SYNC_TOKEN_3",
        ),
        (
            "the password of the entry's only group, none named",
            "webdav",
            webdav.clone(),
            "credential",
            one.id.as_str(),
            None,
            handle(&one.id, &one.groups[0].id, "password"),
            "one-user",
            "FAKE_SYNC_PASSWORD_3",
        ),
    ] {
        let mut target = location;
        target["kind"] = json!(kind);
        target[field] = json!(expected);
        a.session
            .invoke(
                "sync.configure",
                json!({"target": target, "passphrase": PASSPHRASE}),
            )
            .unwrap();
        let settings = (saved(&a.session, "config"), saved(&a.session, "state"));

        // Already saved by handle: nothing to do.
        a.session.upgrade_sync_settings();
        assert_eq!(
            (saved(&a.session, "config"), saved(&a.session, "state")),
            settings,
            "{named}"
        );

        // What the previous version left: unreadable until the program starts.
        as_saved_before_handles(&a.session, field, entry, group);
        assert!(a.session.sync_config().is_err(), "{named}");
        a.session.upgrade_sync_settings();
        // Exactly the settings this version writes, passphrase and agreed base included.
        assert_eq!(saved(&a.session, "config"), settings.0, "{named}");
        assert_eq!(saved(&a.session, "state"), settings.1, "{named}");
        a.session.invoke("sync.run", json!({})).unwrap();
        assert_eq!(
            remote.last_login()[1..],
            [name, value].map(str::to_owned),
            "{named}"
        );
        // Once is enough.
        let config = saved(&a.session, "config");
        a.session.upgrade_sync_settings();
        assert_eq!(saved(&a.session, "config"), config, "{named}");
    }

    // A folder target and no settings at all are left as they are.
    configure(&a.session, PASSPHRASE).unwrap();
    let settings = (saved(&a.session, "config"), saved(&a.session, "state"));
    a.session.upgrade_sync_settings();
    assert_eq!(
        (saved(&a.session, "config"), saved(&a.session, "state")),
        settings
    );
}

#[test]
fn a_reference_that_resolved_to_nothing_still_reports_nothing() {
    let remote = Arc::new(Remote::default());
    let a = device(&remote);
    let both = sync_source(&a.session);
    // Start from settings this version wrote.
    a.session
        .invoke(
            "sync.configure",
            json!({
                "target": {"kind": "github", "owner": "o", "repo": "r",
                           "token": Handle::placeholder(&both.id, &both.groups[1].id, "token")},
                "passphrase": PASSPHRASE,
            }),
        )
        .unwrap();
    for (named, entry, group) in [
        (
            "an entry that is not in the vault",
            uuid::Uuid::new_v4().to_string(),
            None,
        ),
        (
            "no group named for an entry with several",
            both.id.clone(),
            None,
        ),
    ] {
        as_saved_before_handles(&a.session, "token", &entry, group);
        assert!(a.session.sync_config().is_err(), "{named}");
        a.session.upgrade_sync_settings();
        // Readable again, so the user can see and change the target.
        let status = a.session.sync_status().unwrap();
        assert_eq!(
            status.target.unwrap().credential(),
            Some(Handle::placeholder(&entry, "", "token").as_str()),
            "{named}"
        );
        // The run says what the reference would have said, and nothing is opened.
        let opened = remote.opened.load(Ordering::SeqCst);
        let error = a.session.invoke("sync.run", json!({})).unwrap_err();
        assert_eq!(error.code, "SYNC_CREDENTIAL_MISSING", "{named}");
        assert_eq!(remote.opened.load(Ordering::SeqCst), opened, "{named}");
    }
}
