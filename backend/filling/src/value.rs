//! The one place a stored value is read for a write or for a remote sync. Every
//! caller names its values the same way, by handle, so the fields that may be
//! named and the answer to a wrong one are the same whether the value goes
//! into a command, a window, a file or a sync store.
use base64::Engine;
use vault_contracts::{
    credentials::EntryDetail,
    errors::{AppError, Result},
    write::Selection,
};
use zeroize::Zeroizing;

/// The value a selection names. Plaintext leaves this function only into a
/// target of the write or a sync store, never into an answer to a caller.
pub fn value_of(entry: &EntryDetail, selection: &Selection) -> Result<String> {
    let Selection {
        group_id,
        service_id,
        field,
        ..
    } = selection;
    match field.as_str() {
        "environment" | "account" | "password" | "token" | "secret" => {
            entry.group(group_id.as_deref())?.field(field)
        }
        // HTTP Basic: base64 of `account:secret`.
        "basic" => {
            let group = entry.group(group_id.as_deref())?;
            let pair = Zeroizing::new(format!(
                "{}:{}",
                group.field("account")?,
                group.field("secret")?
            ));
            Ok(base64::engine::general_purpose::STANDARD.encode(pair.as_bytes()))
        }
        // Fields of the entry itself; a group named with them is not looked at.
        "url" => Ok(entry.summary.url.clone()),
        "service_url" => Ok(entry.summary.service(service_id.as_deref())?.url.clone()),
        "host" | "port" | "database_name" | "database_type" => {
            let database = entry.summary.database.as_ref().ok_or_else(|| {
                AppError::invalid().with("field", "只有数据库凭据有连接信息字段。")
            })?;
            Ok(match field.as_str() {
                "host" => database.host.clone(),
                "port" => database.port.clone(),
                "database_name" => database.database_name.clone(),
                _ => database.database_type.clone(),
            })
        }
        _ => Err(AppError::invalid().with("field", "不支持的字段。")),
    }
}
