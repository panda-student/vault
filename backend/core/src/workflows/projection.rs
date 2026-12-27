//! AI-safe projection: redact before filtering to prevent a search oracle.
use serde_json::{Map, Value, json};
use vault_contracts::{
    credentials::{Kind, Settings},
    errors::{AppError, Result},
    operations::Search,
    write::Handle,
};
use vault_credentials::CredentialService;
use vault_permissions::output::SharedGuard;

pub(crate) fn metadata(core: &CredentialService, guard: &SharedGuard, id: &str) -> Result<Value> {
    let summary = core.summary(id)?;
    // Each group lists the handles a command target takes, so a credential is
    // used without a second call. A handle names its credential and holds no secret.
    let groups: Vec<Value> = summary
        .groups
        .iter()
        .map(|group| {
            let has_secret = group.has_password || group.has_token;
            let mut handles = Map::new();
            for (field, present) in [
                ("password", group.has_password),
                ("token", group.has_token),
                ("secret", has_secret),
                ("basic", has_secret),
                ("account", !group.account.is_empty()),
            ] {
                if present {
                    handles.insert(
                        field.into(),
                        json!(Handle::placeholder(&summary.id, &group.id, field)),
                    );
                }
            }
            let mut value = json!(group);
            value["handles"] = Value::Object(handles);
            value
        })
        .collect();
    vault_permissions::output::scrub(
        guard,
        json!({
            "id":summary.id,
            "kind":summary.kind,
            "title":summary.title,
            "name":summary.name,
            "groups":groups,
            "url":summary.url,
            "documentationUrl":summary.documentation_url,
            "services":summary.services,
            "tags":summary.tags,
            "database":summary.database,
            "revision":summary.revision,
            "pinned":summary.pinned,
            "siteMissing":matches!(summary.kind, Kind::Password | Kind::Api)
                && summary.url.trim().is_empty(),
            "createdAt":summary.created_at,
            "updatedAt":summary.updated_at
        }),
    )
}
pub(crate) fn search(
    core: &CredentialService,
    guard: &SharedGuard,
    args: Search,
    settings: &Settings,
) -> Result<Value> {
    let query = args.query.to_lowercase();
    if query.len() > 4096 {
        return Err(AppError::invalid().with("query", "搜索词长度不能超过 4096。"));
    }
    let mut entries = Vec::new();
    for summary in core.list("", args.kind)? {
        if !vault_permissions::permitted(
            settings,
            Some(&summary.id),
            &summary.tags,
            vault_permissions::Access::Read,
        ) {
            continue;
        }
        let item = metadata(core, guard, &summary.id)?;
        if args.tag.as_ref().is_some_and(|tag| {
            !item["tags"]
                .as_array()
                .is_some_and(|tags| tags.iter().any(|t| t.as_str() == Some(tag.as_str())))
        }) {
            continue;
        }
        // Searching redacted fields would become an oracle for secrets
        // accidentally placed in names, accounts or URLs.
        if query.is_empty()
            || ["name", "title", "url", "documentationUrl"]
                .iter()
                .any(|field| {
                    item[*field]
                        .as_str()
                        .is_some_and(|v| v.to_lowercase().contains(&query))
                })
            || item["groups"].as_array().is_some_and(|groups| {
                groups.iter().any(|group| {
                    ["account", "environment"].iter().any(|field| {
                        group[*field]
                            .as_str()
                            .is_some_and(|v| v.to_lowercase().contains(&query))
                    })
                })
            })
            || item["tags"].as_array().is_some_and(|tags| {
                tags.iter().any(|t| {
                    t.as_str()
                        .is_some_and(|s| s.to_lowercase().contains(&query))
                })
            })
            || item["database"].as_object().is_some_and(|db| {
                db.values().any(|v| {
                    v.as_str()
                        .is_some_and(|s| s.to_lowercase().contains(&query))
                })
            })
            || item["services"].as_array().is_some_and(|services| {
                services.iter().any(|service| {
                    ["protocol", "url"].iter().any(|field| {
                        service[*field]
                            .as_str()
                            .is_some_and(|v| v.to_lowercase().contains(&query))
                    })
                })
            })
        {
            entries.push(item);
        }
    }
    let has_more = entries.len() > 100;
    entries.truncate(100);
    Ok(json!({
        "entries":entries,
        "hasMore":has_more
    }))
}
