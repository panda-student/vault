//! Puts stored values where placeholders stand and remembers every form of what
//! it put in, so output can be masked before it goes back to the caller. A
//! handle such as `{{vault:<entry id>.<group id>.password}}` names any entry, a
//! short name such as `{{password}}` the credential of `credentialId`. The
//! secret never passes through the caller.
use base64::Engine;
use percent_encoding::{NON_ALPHANUMERIC, utf8_percent_encode};
use vault_contracts::{
    credentials::EntryDetail,
    errors::{AppError, Result},
    write::Handle,
};
use zeroize::Zeroizing;

const TEMPLATE_LIMIT: usize = 4 * 1024 * 1024;
const MASK: &str = "***";

/// One credential group a command may use: its entry by index among the loaded
/// entries, and the group by id (`None` when the entry has a single group).
pub(crate) type Target = (usize, Option<String>);

fn placeholder_error(reason: &str) -> AppError {
    AppError::invalid().with("placeholder", reason)
}

fn remember(masks: &mut Vec<Zeroizing<String>>, value: &str) {
    if value.is_empty() || masks.iter().any(|mask| mask.as_str() == value) {
        return;
    }
    masks.push(Zeroizing::new(value.to_owned()));
}

fn remember_forms(masks: &mut Vec<Zeroizing<String>>, value: &str) {
    let encoded = Zeroizing::new(serde_json::to_string(value).unwrap_or_default());
    let escaped = encoded
        .get(1..encoded.len().saturating_sub(1))
        .unwrap_or("");
    for form in [
        Zeroizing::new(value.to_owned()),
        Zeroizing::new(escaped.to_owned()),
        Zeroizing::new(utf8_percent_encode(value, NON_ALPHANUMERIC).to_string()),
        Zeroizing::new(form_encode(value)),
        Zeroizing::new(base64::engine::general_purpose::STANDARD.encode(value)),
        Zeroizing::new(base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(value)),
        Zeroizing::new(hex(value, false)),
        Zeroizing::new(hex(value, true)),
    ] {
        remember(masks, &form);
    }
}

/// Renders templates and remembers every value it injected, in each form that
/// could come back in a response, so the response can be masked.
pub(crate) struct Injector {
    entries: Vec<EntryDetail>,
    /// The group of `credentialId` that short placeholders name.
    primary: Option<Target>,
    /// The groups handles name, in order of first use.
    handles: Vec<Target>,
    /// The value of the write's `field`, for `{{credential}}`.
    credential: Option<(Zeroizing<String>, bool)>,
    masks: Vec<Zeroizing<String>>,
}

impl Injector {
    /// For a command. `entries` holds the entry of `credentialId` first when
    /// there is one (`has_primary`), then the entries its handles name, each as
    /// `(entry id, group id)` in order of use.
    pub(crate) fn command(
        entries: Vec<EntryDetail>,
        has_primary: bool,
        group_id: Option<String>,
        handles: &[(String, String)],
    ) -> Self {
        let mut targets: Vec<Target> = Vec::new();
        for (entry_id, group_id) in handles {
            // The write loads the entry of every handle before anything runs.
            let index = entries
                .iter()
                .position(|entry| entry.summary.id == *entry_id)
                .expect("the entry of every handle is loaded");
            let target = (index, Some(group_id.clone()));
            if !targets.contains(&target) {
                targets.push(target);
            }
        }
        Self {
            entries,
            primary: has_primary.then(|| (0, group_id)),
            handles: targets,
            credential: None,
            masks: Vec::new(),
        }
    }

    pub(crate) fn entries(&self) -> &[EntryDetail] {
        &self.entries
    }

    /// Every group the command may name: the one short placeholders name first.
    pub(crate) fn targets(&self) -> impl Iterator<Item = &Target> {
        self.primary.iter().chain(self.handles.iter())
    }

    /// Sets what `{{credential}}` stands for; a secret one is masked in output.
    pub(crate) fn with_credential(mut self, value: Zeroizing<String>, secret: bool) -> Self {
        if secret {
            remember_forms(&mut self.masks, &value);
        }
        self.credential = Some((value, secret));
        self
    }

    /// The value a placeholder names: of the group its handle names, or else of
    /// the group short placeholders stand for.
    fn value(&mut self, handle: Option<Handle<'_>>, name: &str) -> Result<Zeroizing<String>> {
        let (entry, group_id, name) = match handle {
            Some(handle) => {
                let entry = self
                    .entries
                    .iter()
                    .find(|entry| entry.summary.id == handle.entry_id)
                    .ok_or_else(|| AppError::new("NOT_FOUND", "句柄指向的条目不存在。"))?;
                (
                    entry,
                    Some(handle.group_id),
                    handle.field.to_ascii_lowercase(),
                )
            }
            None => {
                let (index, group_id) = self.primary.as_ref().ok_or_else(|| {
                    placeholder_error(
                        "{{password}} 这类短占位符需要 credentialId；不带 credentialId 时请写句柄，例如 {{vault:<条目id>.<组id>.password}}。",
                    )
                })?;
                (&self.entries[*index], group_id.as_deref(), name.to_owned())
            }
        };
        let group = entry.group(group_id)?;
        let secret = !matches!(name.as_str(), "account" | "environment");
        let value = Zeroizing::new(match name.as_str() {
            "basic" => {
                let account = Zeroizing::new(group.field("account")?);
                let secret = Zeroizing::new(group.field("secret")?);
                remember_forms(&mut self.masks, &secret);
                base64::engine::general_purpose::STANDARD.encode(format!(
                    "{}:{}",
                    account.as_str(),
                    secret.as_str()
                ))
            }
            "credential" => {
                let (value, secret) = self
                    .credential
                    .as_ref()
                    .ok_or_else(|| placeholder_error("没有可用的 {{credential}} 值。"))?;
                if !secret {
                    return Ok(Zeroizing::new(value.to_string()));
                }
                value.to_string()
            }
            _ => group.field(&name)?,
        });
        if secret {
            remember_forms(&mut self.masks, &value);
        }
        Ok(value)
    }

    /// Replaces handles `{{vault:<entry id>.<group id>.<field>}}` and the short
    /// names `{{account}}`, `{{password}}`, `{{token}}`, `{{secret}}`,
    /// `{{credential}}` and `{{basic}}`, each optionally followed by filters
    /// `|json`, `|url` or `|base64`. A name meant as a handle but malformed is
    /// refused rather than handed on as text; any other `{{...}}` is left as written.
    pub(crate) fn render(&mut self, template: &str) -> Result<Zeroizing<String>> {
        if template.len() > TEMPLATE_LIMIT {
            return Err(placeholder_error("单项内容不能超过 4 MB。"));
        }
        let mut out = Zeroizing::new(String::with_capacity(template.len()));
        let mut rest = template;
        while let Some(start) = rest.find("{{") {
            let Some(length) = rest[start + 2..].find("}}") else {
                break;
            };
            let inner = &rest[start + 2..start + 2 + length];
            let mut parts = inner.split('|').map(str::trim);
            let raw = parts.next().unwrap_or("");
            // Ids keep their case; only short names are matched without it.
            let name = raw.to_ascii_lowercase();
            let handle = Handle::parse(raw);
            if handle.is_none() && Handle::is_name(raw) {
                return Err(placeholder_error(
                    "句柄格式应为 {{vault:<条目id>.<组id>.<字段>}}，例如 {{vault:<条目id>.<组id>.token}}。",
                ));
            }
            if handle.is_none()
                && !matches!(
                    name.as_str(),
                    "account" | "password" | "token" | "secret" | "credential" | "basic"
                )
            {
                out.push_str(&rest[..start + 2 + length + 2]);
                rest = &rest[start + 2 + length + 2..];
                continue;
            }
            let secret = match handle.as_ref() {
                Some(handle) => {
                    !handle.field.eq_ignore_ascii_case("account")
                        && !handle.field.eq_ignore_ascii_case("environment")
                }
                None => match name.as_str() {
                    "account" => false,
                    "credential" => self.credential.as_ref().is_some_and(|(_, secret)| *secret),
                    _ => true,
                },
            };
            let mut value = self.value(handle, &name)?;
            for filter in parts {
                value = Zeroizing::new(match filter.to_ascii_lowercase().as_str() {
                    "json" => {
                        let encoded = Zeroizing::new(
                            serde_json::to_string(value.as_str())
                                .map_err(|_| AppError::invalid())?,
                        );
                        encoded[1..encoded.len() - 1].to_owned()
                    }
                    "url" => utf8_percent_encode(&value, NON_ALPHANUMERIC).to_string(),
                    "base64" => base64::engine::general_purpose::STANDARD.encode(value.as_str()),
                    _ => {
                        return Err(placeholder_error(
                            "占位符过滤器只支持 json、url、base64，例如 {{password|json}}。",
                        ));
                    }
                });
                if secret {
                    remember(&mut self.masks, &value);
                }
            }
            out.push_str(&rest[..start]);
            out.push_str(&value);
            rest = &rest[start + 2 + length + 2..];
        }
        out.push_str(rest);
        Ok(out)
    }

    /// Remembers every secret of each group the command may name, so a stream
    /// can be masked before anything was injected into it. Returns how many
    /// forms are known.
    pub(crate) fn prime(&mut self) -> usize {
        for (index, group_id) in self.primary.iter().chain(self.handles.iter()) {
            let Some(group) = self
                .entries
                .get(*index)
                .and_then(|entry| entry.group(group_id.as_deref()).ok())
            else {
                continue;
            };
            for name in ["password", "token"] {
                if let Ok(value) = group.field(name) {
                    remember_forms(&mut self.masks, &value);
                }
            }
        }
        self.masks.len()
    }

    /// Masks every injected value in program output, longest first so a value
    /// is not left half masked by a shorter one it contains. Output cut at the
    /// size limit may end with the first part of a value; that tail is dropped.
    pub(crate) fn mask_output(&self, bytes: &[u8], truncated: bool) -> String {
        let mut masks: Vec<&[u8]> = self.masks.iter().map(|mask| mask.as_bytes()).collect();
        masks.sort_by_key(|mask| std::cmp::Reverse(mask.len()));
        let mut out = Zeroizing::new(Vec::with_capacity(bytes.len()));
        let mut index = 0;
        'scan: while index < bytes.len() {
            for mask in &masks {
                if bytes[index..].starts_with(mask) {
                    out.extend_from_slice(MASK.as_bytes());
                    index += mask.len();
                    continue 'scan;
                }
            }
            if truncated
                && masks.iter().any(|mask| {
                    mask.len() > bytes.len() - index && mask.starts_with(&bytes[index..])
                })
            {
                break;
            }
            out.push(bytes[index]);
            index += 1;
        }
        String::from_utf8_lossy(&out).into_owned()
    }
}

fn hex(value: &str, upper: bool) -> String {
    value
        .bytes()
        .map(|byte| {
            if upper {
                format!("{byte:02X}")
            } else {
                format!("{byte:02x}")
            }
        })
        .collect()
}

fn form_encode(value: &str) -> String {
    url::form_urlencoded::byte_serialize(value.as_bytes()).collect()
}
