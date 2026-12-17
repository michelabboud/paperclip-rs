//! External objects (W2-11): cached provider snapshots linked to issues
//! through mention rows. Reads project stored snapshots only; writes come
//! from source sync (detector in the server crate) and the W2-11b refresh.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use paperclip_domain::{new_id, now};
use serde_json::{Value, json};
use time::OffsetDateTime;
use uuid::Uuid;

use super::{Store, StoreError, StoreResult, fmt_time, int, opt_text, text};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExternalSource {
    Title,
    Description,
    Comment(Uuid),
    Document(Uuid),
}

impl ExternalSource {
    fn kind(self) -> &'static str {
        match self {
            ExternalSource::Title => "title",
            ExternalSource::Description => "description",
            ExternalSource::Comment(_) => "comment",
            ExternalSource::Document(_) => "document",
        }
    }

    fn record_id(self) -> Option<Uuid> {
        match self {
            ExternalSource::Title | ExternalSource::Description => None,
            ExternalSource::Comment(id) | ExternalSource::Document(id) => Some(id),
        }
    }
}

pub struct ExternalMentionInput {
    pub canonical_url: String,
    pub canonical_identity: Value,
    pub canonical_hash: String,
    pub provider_key: String,
    pub detector_key: String,
    pub object_type: String,
    pub external_id: String,
    pub display_key: Option<String>,
    pub icon_key: Option<String>,
    pub display_title: String,
    pub confidence: String,
}

const OBJECT_COLUMNS: &str = "o.id AS o_id, o.company_id AS o_company_id, \
    o.provider_key AS o_provider_key, o.plugin_id AS o_plugin_id, \
    o.object_type AS o_object_type, o.external_id AS o_external_id, \
    o.sanitized_canonical_url AS o_sanitized_canonical_url, \
    o.canonical_identity_hash AS o_canonical_identity_hash, \
    o.display_key AS o_display_key, o.icon_key AS o_icon_key, \
    o.display_title AS o_display_title, o.status_key AS o_status_key, \
    o.status_label AS o_status_label, o.status_icon_key AS o_status_icon_key, \
    o.status_category AS o_status_category, o.status_tone AS o_status_tone, \
    o.liveness AS o_liveness, o.is_terminal AS o_is_terminal, \
    o.data_json AS o_data_json, o.remote_version AS o_remote_version, \
    o.etag AS o_etag, o.last_resolved_at AS o_last_resolved_at, \
    o.last_changed_at AS o_last_changed_at, o.last_error_at AS o_last_error_at, \
    o.next_refresh_at AS o_next_refresh_at, \
    o.refresh_started_at AS o_refresh_started_at, \
    o.last_error_code AS o_last_error_code, \
    o.last_error_message AS o_last_error_message, \
    o.created_at AS o_created_at, o.updated_at AS o_updated_at";

const MENTION_COLUMNS: &str = "m.id AS m_id, m.company_id AS m_company_id, \
    m.source_issue_id AS m_source_issue_id, m.source_kind AS m_source_kind, \
    m.source_record_id AS m_source_record_id, m.document_key AS m_document_key, \
    m.property_key AS m_property_key, \
    m.matched_text_redacted AS m_matched_text_redacted, \
    m.sanitized_display_url AS m_sanitized_display_url, \
    m.canonical_identity_hash AS m_canonical_identity_hash, \
    m.canonical_identity_json AS m_canonical_identity_json, \
    m.object_id AS m_object_id, m.provider_key AS m_provider_key, \
    m.detector_key AS m_detector_key, m.object_type AS m_object_type, \
    m.confidence AS m_confidence, \
    m.created_by_plugin_id AS m_created_by_plugin_id, \
    m.created_at AS m_created_at, m.updated_at AS m_updated_at";

fn source_label(kind: &str, document_key: Option<String>, property_key: Option<String>) -> String {
    match kind {
        "title" => "Title".to_owned(),
        "description" => "Description".to_owned(),
        "comment" => "Comment".to_owned(),
        "document" => match document_key {
            Some(key) => format!("Document: {key}"),
            None => "Document".to_owned(),
        },
        "property" => match property_key {
            Some(key) => format!("Property: {key}"),
            None => "Property".to_owned(),
        },
        _ => "Plugin".to_owned(),
    }
}

fn parse_stored_json(raw: &str) -> Value {
    serde_json::from_str(raw).unwrap_or(Value::Null)
}

struct ObjectFields {
    id: String,
    company_id: String,
    provider_key: String,
    plugin_id: Option<String>,
    object_type: String,
    external_id: String,
    sanitized_canonical_url: Option<String>,
    canonical_identity_hash: Option<String>,
    display_key: Option<String>,
    icon_key: Option<String>,
    display_title: Option<String>,
    status_key: Option<String>,
    status_label: Option<String>,
    status_icon_key: Option<String>,
    status_category: String,
    status_tone: String,
    liveness: String,
    is_terminal: bool,
    data_json: String,
    remote_version: Option<String>,
    etag: Option<String>,
    last_resolved_at: Option<String>,
    last_changed_at: Option<String>,
    last_error_at: Option<String>,
    next_refresh_at: Option<String>,
    refresh_started_at: Option<String>,
    last_error_code: Option<String>,
    last_error_message: Option<String>,
    created_at: String,
    updated_at: String,
}

fn fields_from(row: &sqlx::any::AnyRow, prefix: &str) -> StoreResult<ObjectFields> {
    let column = |name: &str| format!("{prefix}{name}");
    Ok(ObjectFields {
        id: text(row, &column("id"))?,
        company_id: text(row, &column("company_id"))?,
        provider_key: text(row, &column("provider_key"))?,
        plugin_id: opt_text(row, &column("plugin_id"))?,
        object_type: text(row, &column("object_type"))?,
        external_id: text(row, &column("external_id"))?,
        sanitized_canonical_url: opt_text(row, &column("sanitized_canonical_url"))?,
        canonical_identity_hash: opt_text(row, &column("canonical_identity_hash"))?,
        display_key: opt_text(row, &column("display_key"))?,
        icon_key: opt_text(row, &column("icon_key"))?,
        display_title: opt_text(row, &column("display_title"))?,
        status_key: opt_text(row, &column("status_key"))?,
        status_label: opt_text(row, &column("status_label"))?,
        status_icon_key: opt_text(row, &column("status_icon_key"))?,
        status_category: text(row, &column("status_category"))?,
        status_tone: text(row, &column("status_tone"))?,
        liveness: text(row, &column("liveness"))?,
        is_terminal: int(row, &column("is_terminal"))? != 0,
        data_json: text(row, &column("data_json"))?,
        remote_version: opt_text(row, &column("remote_version"))?,
        etag: opt_text(row, &column("etag"))?,
        last_resolved_at: opt_text(row, &column("last_resolved_at"))?,
        last_changed_at: opt_text(row, &column("last_changed_at"))?,
        last_error_at: opt_text(row, &column("last_error_at"))?,
        next_refresh_at: opt_text(row, &column("next_refresh_at"))?,
        refresh_started_at: opt_text(row, &column("refresh_started_at"))?,
        last_error_code: opt_text(row, &column("last_error_code"))?,
        last_error_message: opt_text(row, &column("last_error_message"))?,
        created_at: text(row, &column("created_at"))?,
        updated_at: text(row, &column("updated_at"))?,
    })
}

const OBJECT_COLUMNS_PLAIN: &str = "id, company_id, provider_key, plugin_id,     object_type, external_id, sanitized_canonical_url, canonical_identity_hash,     display_key, icon_key, display_title, status_key, status_label,     status_icon_key, status_category, status_tone, liveness, is_terminal,     data_json, remote_version, etag, last_resolved_at, last_changed_at,     last_error_at, next_refresh_at, refresh_started_at, refresh_token,     last_error_code, last_error_message, created_at, updated_at";

fn project_object(fields: &ObjectFields, at: &str) -> Value {
    let liveness = if !fields.is_terminal
        && fields.liveness == "fresh"
        && fields
            .next_refresh_at
            .as_deref()
            .is_some_and(|next| next <= at)
    {
        "stale".to_owned()
    } else {
        fields.liveness.clone()
    };
    let data = parse_stored_json(&fields.data_json);
    json!({
        "id": fields.id,
        "companyId": fields.company_id,
        "providerKey": fields.provider_key,
        "pluginId": fields.plugin_id,
        "objectType": fields.object_type,
        "externalId": fields.external_id,
        "sanitizedCanonicalUrl": fields.sanitized_canonical_url,
        "canonicalIdentityHash": fields.canonical_identity_hash,
        "displayKey": fields.display_key,
        "iconKey": fields.icon_key,
        "displayTitle": fields.display_title,
        "statusKey": fields.status_key,
        "statusLabel": fields.status_label,
        "statusIconKey": fields.status_icon_key,
        "statusCategory": fields.status_category,
        "statusTone": fields.status_tone,
        "liveness": liveness,
        "isTerminal": fields.is_terminal,
        "data": if data.is_object() { data } else { json!({}) },
        "remoteVersion": fields.remote_version,
        "etag": fields.etag,
        "lastResolvedAt": fields.last_resolved_at,
        "lastChangedAt": fields.last_changed_at,
        "lastErrorAt": fields.last_error_at,
        "nextRefreshAt": fields.next_refresh_at,
        "refreshStartedAt": fields.refresh_started_at,
        "lastErrorCode": fields.last_error_code,
        "lastErrorMessage": fields.last_error_message,
        "createdAt": fields.created_at,
        "updatedAt": fields.updated_at,
    })
}

fn object_value(row: &sqlx::any::AnyRow, at: &str) -> StoreResult<Option<Value>> {
    if opt_text(row, "o_id")?.is_none() {
        return Ok(None);
    }
    Ok(Some(project_object(&fields_from(row, "o_")?, at)))
}

fn mention_value(row: &sqlx::any::AnyRow) -> StoreResult<Value> {
    let identity_raw = opt_text(row, "m_canonical_identity_json")?;
    let identity = match identity_raw.as_deref() {
        Some(raw) => {
            let parsed = parse_stored_json(raw);
            if parsed.is_object() {
                parsed
            } else {
                Value::Null
            }
        }
        None => Value::Null,
    };
    Ok(json!({
        "id": text(row, "m_id")?,
        "companyId": text(row, "m_company_id")?,
        "sourceIssueId": text(row, "m_source_issue_id")?,
        "sourceKind": text(row, "m_source_kind")?,
        "sourceRecordId": opt_text(row, "m_source_record_id")?,
        "documentKey": opt_text(row, "m_document_key")?,
        "propertyKey": opt_text(row, "m_property_key")?,
        "matchedTextRedacted": opt_text(row, "m_matched_text_redacted")?,
        "sanitizedDisplayUrl": opt_text(row, "m_sanitized_display_url")?,
        "canonicalIdentityHash": opt_text(row, "m_canonical_identity_hash")?,
        "canonicalIdentity": identity,
        "objectId": opt_text(row, "m_object_id")?,
        "providerKey": opt_text(row, "m_provider_key")?,
        "detectorKey": opt_text(row, "m_detector_key")?,
        "objectType": opt_text(row, "m_object_type")?,
        "confidence": text(row, "m_confidence")?,
        "createdByPluginId": opt_text(row, "m_created_by_plugin_id")?,
        "createdAt": text(row, "m_created_at")?,
        "updatedAt": text(row, "m_updated_at")?,
    }))
}

impl Store {
    /// Whether the experimental `enableExternalObjects` flag is on.
    /// An absent settings row reads as disabled.
    pub async fn external_objects_enabled(&self) -> StoreResult<bool> {
        let row = sqlx::query(
            "SELECT experimental_json FROM instance_settings WHERE singleton_key = 'default'",
        )
        .fetch_optional(self.pool())
        .await?;
        let Some(row) = row else {
            return Ok(false);
        };
        let raw = text(&row, "experimental_json")?;
        let value: Value = serde_json::from_str(&raw).map_err(|err| {
            StoreError::InvalidJson("experimental_json".to_owned(), err.to_string())
        })?;
        Ok(value.get("enableExternalObjects").and_then(Value::as_bool) == Some(true))
    }

    /// Grouped mention projections for the requested issues. Issues with
    /// no live mentions get no map entry. Groups are in first-seen order
    /// by object ID (or mention ID when the object is null).
    pub async fn list_external_object_groups(
        &self,
        cid: Uuid,
        ids: &BTreeSet<Uuid>,
        at: OffsetDateTime,
    ) -> StoreResult<BTreeMap<Uuid, Vec<Value>>> {
        let mut groups: BTreeMap<Uuid, Vec<Value>> = BTreeMap::new();
        if ids.is_empty() {
            return Ok(groups);
        }
        let at_text = fmt_time(at);
        let ordered: Vec<Uuid> = ids.iter().copied().collect();
        for chunk in ordered.chunks(200) {
            let placeholders = chunk.iter().map(|_| "?").collect::<Vec<_>>().join(", ");
            let sql = format!(
                "SELECT {MENTION_COLUMNS}, {OBJECT_COLUMNS} \
                 FROM external_object_mentions m \
                 LEFT JOIN external_objects o \
                   ON o.id = m.object_id AND o.company_id = m.company_id \
                 WHERE m.company_id = ? AND m.source_issue_id IN ({placeholders}) \
                   AND (m.source_kind <> 'comment' OR EXISTS ( \
                     SELECT 1 FROM issue_comments c \
                     WHERE c.id = m.source_record_id \
                       AND c.company_id = m.company_id \
                       AND c.issue_id = m.source_issue_id \
                       AND c.deleted_at IS NULL)) \
                   AND (m.source_kind <> 'document' OR EXISTS ( \
                     SELECT 1 FROM issue_documents d \
                     WHERE d.document_id = m.source_record_id \
                       AND d.key = m.document_key \
                       AND d.issue_id = m.source_issue_id \
                       AND d.company_id = m.company_id)) \
                 ORDER BY m.source_kind, m.created_at, m.id"
            );
            let mut query = sqlx::query(sqlx::AssertSqlSafe(sql)).bind(cid.to_string());
            for id in chunk {
                query = query.bind(id.to_string());
            }
            let rows = query.fetch_all(self.pool()).await?;
            let mut group_index: HashMap<(Uuid, String), usize> = HashMap::new();
            for row in &rows {
                let issue_id =
                    super::parse_uuid("m_source_issue_id", &text(row, "m_source_issue_id")?)?;
                let mention = mention_value(row)?;
                let object = object_value(row, &at_text)?;
                let group_key = match (&object, opt_text(row, "m_object_id")?) {
                    (Some(obj), _) => obj["id"].as_str().unwrap_or_default().to_owned(),
                    (None, Some(object_id)) => object_id,
                    (None, None) => format!("mention:{}", text(row, "m_id")?),
                };
                let label = source_label(
                    &text(row, "m_source_kind")?,
                    opt_text(row, "m_document_key")?,
                    opt_text(row, "m_property_key")?,
                );
                let issue_groups = groups.entry(issue_id).or_default();
                let index = match group_index.get(&(issue_id, group_key.clone())) {
                    Some(index) => *index,
                    None => {
                        issue_groups.push(json!({
                            "object": object,
                            "mentions": [],
                            "mentionCount": 0,
                            "sourceLabels": [],
                        }));
                        let index = issue_groups.len() - 1;
                        group_index.insert((issue_id, group_key), index);
                        index
                    }
                };
                let group = &mut issue_groups[index];
                group["mentions"]
                    .as_array_mut()
                    .expect("mentions array")
                    .push(mention);
                let labels = group["sourceLabels"].as_array_mut().expect("labels array");
                if !labels.iter().any(|existing| existing == &json!(label)) {
                    labels.push(Value::String(label));
                }
            }
        }
        for issue_groups in groups.values_mut() {
            for group in issue_groups {
                let count = group["mentions"].as_array().map_or(0, Vec::len);
                group["mentionCount"] = json!(count);
            }
        }
        Ok(groups)
    }

    /// Title, description, live comment IDs and linked document IDs for
    /// one issue, in that order (comments/documents then by ID). A
    /// missing or foreign issue yields no records.
    pub async fn list_external_source_records(
        &self,
        cid: Uuid,
        issue: Uuid,
    ) -> StoreResult<Vec<ExternalSource>> {
        let issue_row = sqlx::query("SELECT id FROM issues WHERE id = ? AND company_id = ?")
            .bind(issue.to_string())
            .bind(cid.to_string())
            .fetch_optional(self.pool())
            .await?;
        if issue_row.is_none() {
            return Ok(Vec::new());
        }
        let mut sources = vec![ExternalSource::Title, ExternalSource::Description];
        let comment_rows = sqlx::query(
            "SELECT id FROM issue_comments \
             WHERE company_id = ? AND issue_id = ? AND deleted_at IS NULL ORDER BY id",
        )
        .bind(cid.to_string())
        .bind(issue.to_string())
        .fetch_all(self.pool())
        .await?;
        for row in &comment_rows {
            sources.push(ExternalSource::Comment(super::parse_uuid(
                "id",
                &text(row, "id")?,
            )?));
        }
        let document_rows = sqlx::query(
            "SELECT d.document_id AS document_id FROM issue_documents d \
             JOIN documents doc ON doc.id = d.document_id AND doc.company_id = d.company_id \
             WHERE d.company_id = ? AND d.issue_id = ? ORDER BY d.document_id",
        )
        .bind(cid.to_string())
        .bind(issue.to_string())
        .fetch_all(self.pool())
        .await?;
        for row in &document_rows {
            sources.push(ExternalSource::Document(super::parse_uuid(
                "document_id",
                &text(row, "document_id")?,
            )?));
        }
        Ok(sources)
    }
}

struct LoadedSource {
    text: Option<String>,
    trust: Option<Value>,
    document_key: Option<String>,
    present: bool,
}

fn decode_source_trust(raw: Option<String>) -> StoreResult<Option<Value>> {
    match raw {
        None => Ok(None),
        Some(text_value) => {
            let parsed: Value = serde_json::from_str(&text_value).map_err(|err| {
                StoreError::InvalidJson("source_trust".to_owned(), err.to_string())
            })?;
            Ok(if parsed.is_null() { None } else { Some(parsed) })
        }
    }
}

impl Store {
    /// Reconcile one issue source (title, description, comment or
    /// document) against the detector output inside one write
    /// transaction. A deleted or unavailable issue returns success
    /// without creating data.
    pub async fn sync_external_object_source(
        &self,
        cid: Uuid,
        issue: Uuid,
        source: ExternalSource,
        detect: impl FnOnce(&str, Option<&Value>) -> Vec<ExternalMentionInput>,
    ) -> StoreResult<()> {
        let mut tx = self.begin_write().await?;
        let locked = sqlx::query("UPDATE issues SET id = id WHERE company_id = ? AND id = ?")
            .bind(cid.to_string())
            .bind(issue.to_string())
            .execute(&mut *tx)
            .await?;
        if locked.rows_affected() == 0 {
            return Ok(());
        }
        let kind = source.kind();
        let loaded = match source {
            ExternalSource::Title => {
                let row = sqlx::query(
                    "SELECT title, source_trust FROM issues WHERE id = ? AND company_id = ?",
                )
                .bind(issue.to_string())
                .bind(cid.to_string())
                .fetch_optional(&mut *tx)
                .await?;
                match row {
                    Some(row) => LoadedSource {
                        text: opt_text(&row, "title")?,
                        trust: decode_source_trust(opt_text(&row, "source_trust")?)?,
                        document_key: None,
                        present: true,
                    },
                    None => LoadedSource {
                        text: None,
                        trust: None,
                        document_key: None,
                        present: false,
                    },
                }
            }
            ExternalSource::Description => {
                let row = sqlx::query(
                    "SELECT description, source_trust FROM issues \
                     WHERE id = ? AND company_id = ?",
                )
                .bind(issue.to_string())
                .bind(cid.to_string())
                .fetch_optional(&mut *tx)
                .await?;
                match row {
                    Some(row) => LoadedSource {
                        text: opt_text(&row, "description")?,
                        trust: decode_source_trust(opt_text(&row, "source_trust")?)?,
                        document_key: None,
                        present: true,
                    },
                    None => LoadedSource {
                        text: None,
                        trust: None,
                        document_key: None,
                        present: false,
                    },
                }
            }
            ExternalSource::Comment(comment_id) => {
                let row = sqlx::query(
                    "SELECT body, source_trust FROM issue_comments \
                     WHERE id = ? AND company_id = ? AND issue_id = ? \
                       AND deleted_at IS NULL",
                )
                .bind(comment_id.to_string())
                .bind(cid.to_string())
                .bind(issue.to_string())
                .fetch_optional(&mut *tx)
                .await?;
                match row {
                    Some(row) => LoadedSource {
                        text: opt_text(&row, "body")?,
                        trust: decode_source_trust(opt_text(&row, "source_trust")?)?,
                        document_key: None,
                        present: true,
                    },
                    None => LoadedSource {
                        text: None,
                        trust: None,
                        document_key: None,
                        present: false,
                    },
                }
            }
            ExternalSource::Document(document_id) => {
                let row = sqlx::query(
                    "SELECT doc.latest_body AS body, doc.source_trust AS source_trust, \
                            d.key AS document_key \
                     FROM documents doc \
                     JOIN issue_documents d \
                       ON d.document_id = doc.id AND d.company_id = doc.company_id \
                     WHERE doc.id = ? AND doc.company_id = ? \
                       AND d.issue_id = ? AND d.company_id = ?",
                )
                .bind(document_id.to_string())
                .bind(cid.to_string())
                .bind(issue.to_string())
                .bind(cid.to_string())
                .fetch_optional(&mut *tx)
                .await?;
                match row {
                    Some(row) => LoadedSource {
                        text: opt_text(&row, "body")?,
                        trust: decode_source_trust(opt_text(&row, "source_trust")?)?,
                        document_key: opt_text(&row, "document_key")?,
                        present: true,
                    },
                    None => LoadedSource {
                        text: None,
                        trust: None,
                        document_key: None,
                        present: false,
                    },
                }
            }
        };
        if !loaded.present {
            if let Some(record_id) = source.record_id() {
                sqlx::query(
                    "DELETE FROM external_object_mentions \
                     WHERE company_id = ? AND source_issue_id = ? \
                       AND source_kind = ? AND source_record_id = ?",
                )
                .bind(cid.to_string())
                .bind(issue.to_string())
                .bind(kind)
                .bind(record_id.to_string())
                .execute(&mut *tx)
                .await?;
            }
            tx.commit().await?;
            return Ok(());
        }
        let detections = match loaded.text.as_deref() {
            Some(text_value) => detect(text_value, loaded.trust.as_ref()),
            None => Vec::new(),
        };
        let now_text = fmt_time(now());
        // Upsert one object row per distinct detection, keeping the
        // stored snapshot (status, liveness, data) on conflict.
        let mut object_by_hash: HashMap<String, String> = HashMap::new();
        for input in &detections {
            if object_by_hash.contains_key(&input.canonical_hash) {
                continue;
            }
            sqlx::query(
                "INSERT INTO external_objects \
                   (id, company_id, provider_key, plugin_id, object_type, \
                    external_id, sanitized_canonical_url, \
                    canonical_identity_hash, display_key, icon_key, \
                    display_title, status_category, status_tone, liveness, \
                    is_terminal, data_json, next_refresh_at, \
                    created_at, updated_at) \
                 VALUES (?, ?, ?, NULL, ?, ?, ?, ?, ?, ?, ?, \
                         'unknown', 'neutral', 'unknown', 0, '{}', ?, ?, ?) \
                 ON CONFLICT (company_id, provider_key, object_type, external_id) \
                 DO UPDATE SET \
                    sanitized_canonical_url = excluded.sanitized_canonical_url, \
                    canonical_identity_hash = excluded.canonical_identity_hash, \
                    display_key = excluded.display_key, \
                    icon_key = excluded.icon_key, \
                    display_title = excluded.display_title, \
                    next_refresh_at = COALESCE(external_objects.next_refresh_at, \
                                               excluded.next_refresh_at), \
                    updated_at = excluded.updated_at",
            )
            .bind(new_id().to_string())
            .bind(cid.to_string())
            .bind(&input.provider_key)
            .bind(&input.object_type)
            .bind(&input.external_id)
            .bind(&input.canonical_url)
            .bind(&input.canonical_hash)
            .bind(&input.display_key)
            .bind(&input.icon_key)
            .bind(&input.display_title)
            .bind(&now_text)
            .bind(&now_text)
            .bind(&now_text)
            .execute(&mut *tx)
            .await?;
            let object_row = sqlx::query(
                "SELECT id FROM external_objects \
                 WHERE company_id = ? AND provider_key = ? \
                   AND object_type = ? AND external_id = ?",
            )
            .bind(cid.to_string())
            .bind(&input.provider_key)
            .bind(&input.object_type)
            .bind(&input.external_id)
            .fetch_one(&mut *tx)
            .await?;
            object_by_hash.insert(input.canonical_hash.clone(), text(&object_row, "id")?);
        }
        // Reconcile mentions for exactly this source scope.
        let record_key = source
            .record_id()
            .map(|id| id.to_string())
            .unwrap_or_default();
        let document_key = loaded.document_key.clone().unwrap_or_default();
        let existing_rows = sqlx::query(
            "SELECT id, canonical_identity_hash FROM external_object_mentions \
             WHERE company_id = ? AND source_issue_id = ? AND source_kind = ? \
               AND COALESCE(source_record_id, '') = ? \
               AND COALESCE(document_key, '') = ? \
               AND COALESCE(property_key, '') = ''",
        )
        .bind(cid.to_string())
        .bind(issue.to_string())
        .bind(kind)
        .bind(&record_key)
        .bind(&document_key)
        .fetch_all(&mut *tx)
        .await?;
        let mut existing_by_hash: HashMap<String, String> = HashMap::new();
        for row in &existing_rows {
            if let Some(hash) = opt_text(row, "canonical_identity_hash")? {
                existing_by_hash.insert(hash, text(row, "id")?);
            }
        }
        let mut surviving: BTreeSet<String> = BTreeSet::new();
        for input in &detections {
            if !surviving.insert(input.canonical_hash.clone()) {
                continue;
            }
            let object_id = object_by_hash
                .get(&input.canonical_hash)
                .expect("object upserted above")
                .clone();
            let identity_json = serde_json::to_string(&input.canonical_identity)
                .unwrap_or_else(|_| "null".to_owned());
            match existing_by_hash.get(&input.canonical_hash) {
                Some(mention_id) => {
                    sqlx::query(
                        "UPDATE external_object_mentions SET \
                            object_id = ?, provider_key = ?, detector_key = ?, \
                            object_type = ?, matched_text_redacted = ?, \
                            sanitized_display_url = ?, \
                            canonical_identity_json = ?, confidence = ?, \
                            updated_at = ? \
                         WHERE id = ?",
                    )
                    .bind(&object_id)
                    .bind(&input.provider_key)
                    .bind(&input.detector_key)
                    .bind(&input.object_type)
                    .bind(&input.canonical_url)
                    .bind(&input.canonical_url)
                    .bind(&identity_json)
                    .bind(&input.confidence)
                    .bind(&now_text)
                    .bind(mention_id)
                    .execute(&mut *tx)
                    .await?;
                }
                None => {
                    sqlx::query(
                        "INSERT INTO external_object_mentions \
                           (id, company_id, source_issue_id, source_kind, \
                            source_record_id, document_key, property_key, \
                            matched_text_redacted, sanitized_display_url, \
                            canonical_identity_hash, canonical_identity_json, \
                            object_id, provider_key, detector_key, object_type, \
                            confidence, created_by_plugin_id, \
                            created_at, updated_at) \
                         VALUES (?, ?, ?, ?, ?, ?, NULL, ?, ?, ?, ?, ?, ?, ?, ?, \
                                 ?, NULL, ?, ?)",
                    )
                    .bind(new_id().to_string())
                    .bind(cid.to_string())
                    .bind(issue.to_string())
                    .bind(kind)
                    .bind(source.record_id().map(|id| id.to_string()))
                    .bind(if matches!(source, ExternalSource::Document(_)) {
                        loaded.document_key.clone()
                    } else {
                        None
                    })
                    .bind(&input.canonical_url)
                    .bind(&input.canonical_url)
                    .bind(&input.canonical_hash)
                    .bind(&identity_json)
                    .bind(&object_id)
                    .bind(&input.provider_key)
                    .bind(&input.detector_key)
                    .bind(&input.object_type)
                    .bind(&input.confidence)
                    .bind(&now_text)
                    .bind(&now_text)
                    .execute(&mut *tx)
                    .await?;
                }
            }
        }
        for (hash, mention_id) in &existing_by_hash {
            if !surviving.contains(hash) {
                sqlx::query("DELETE FROM external_object_mentions WHERE id = ?")
                    .bind(mention_id)
                    .execute(&mut *tx)
                    .await?;
            }
        }
        tx.commit().await?;
        Ok(())
    }
}

pub enum ExternalRefreshClaim {
    Gone,
    Backoff(Value),
    InProgress(Value),
    Claimed { object: Value, token: Uuid },
    AgentAuthorityChanged,
}

pub enum ExternalRefreshOutcome {
    NoResolver,
    Resolved(Value),
    Failed {
        liveness: &'static str,
        error_code: &'static str,
        error_message: &'static str,
        retry_after_secs: u32,
    },
}

pub struct ExternalRefreshActor<'a> {
    pub actor_id: &'a str,
    pub agent_id: Option<Uuid>,
    pub run_id: Option<Uuid>,
    pub responsible_user_id: Option<&'a str>,
}

const LIVE_LINK_EXISTS: &str = "EXISTS (SELECT 1 FROM external_object_mentions m \
    WHERE m.company_id = ? AND m.object_id = external_objects.id \
      AND m.source_issue_id = ? \
      AND (m.source_kind <> 'comment' OR EXISTS ( \
        SELECT 1 FROM issue_comments c \
        WHERE c.id = m.source_record_id \
          AND c.company_id = m.company_id \
          AND c.issue_id = m.source_issue_id \
          AND c.deleted_at IS NULL)) \
      AND (m.source_kind <> 'document' OR EXISTS ( \
        SELECT 1 FROM issue_documents d \
        WHERE d.document_id = m.source_record_id \
          AND d.key = m.document_key \
          AND d.issue_id = m.source_issue_id \
          AND d.company_id = m.company_id)))";

impl Store {
    /// Claim one linked object for refresh under the company tree
    /// lock. Rechecks agent ownership, then locks the object only
    /// while a live-source mention still links this issue to it.
    pub async fn claim_external_refresh(
        &self,
        cid: Uuid,
        issue: Uuid,
        id: Uuid,
        at: OffsetDateTime,
        actor: &ExternalRefreshActor<'_>,
    ) -> StoreResult<ExternalRefreshClaim> {
        let mut tx = self.begin_tree_write(cid).await?;
        let at_text = fmt_time(at);
        let issue_row = sqlx::query(
            "SELECT assignee_agent_id, status, checkout_run_id, execution_run_id \
             FROM issues WHERE id = ? AND company_id = ?",
        )
        .bind(issue.to_string())
        .bind(cid.to_string())
        .fetch_optional(&mut *tx)
        .await?;
        let Some(issue_row) = issue_row else {
            return Ok(ExternalRefreshClaim::Gone);
        };
        if let Some(agent_id) = actor.agent_id {
            let assignee = super::opt_uuid(&issue_row, "assignee_agent_id")?;
            let mut changed = assignee != Some(agent_id);
            if !changed
                && text(&issue_row, "status")? == "in_progress"
                && let Some(run_id) = actor.run_id
            {
                let checkout = super::opt_uuid(&issue_row, "checkout_run_id")?;
                let execution = super::opt_uuid(&issue_row, "execution_run_id")?;
                if checkout != Some(run_id) || execution.is_some_and(|value| value != run_id) {
                    changed = true;
                }
            }
            if changed {
                return Ok(ExternalRefreshClaim::AgentAuthorityChanged);
            }
        }
        let lock_sql = format!(
            "UPDATE external_objects SET id = id \
             WHERE company_id = ? AND id = ? AND {LIVE_LINK_EXISTS}"
        );
        let locked = sqlx::query(sqlx::AssertSqlSafe(lock_sql))
            .bind(cid.to_string())
            .bind(id.to_string())
            .bind(cid.to_string())
            .bind(issue.to_string())
            .execute(&mut *tx)
            .await?;
        if locked.rows_affected() == 0 {
            return Ok(ExternalRefreshClaim::Gone);
        }
        let object_sql = format!(
            "SELECT {OBJECT_COLUMNS_PLAIN} FROM external_objects \
             WHERE company_id = ? AND id = ?"
        );
        let row = sqlx::query(sqlx::AssertSqlSafe(object_sql))
            .bind(cid.to_string())
            .bind(id.to_string())
            .fetch_one(&mut *tx)
            .await?;
        let fields = fields_from(&row, "")?;
        if let Some(next) = &fields.next_refresh_at
            && next.as_str() > at_text.as_str()
        {
            return Ok(ExternalRefreshClaim::Backoff(project_object(
                &fields, &at_text,
            )));
        }
        if let Some(started) = &fields.refresh_started_at {
            let cutoff = fmt_time(at - time::Duration::seconds(300));
            if started.as_str() > cutoff.as_str() {
                return Ok(ExternalRefreshClaim::InProgress(project_object(
                    &fields, &at_text,
                )));
            }
        }
        let token = new_id();
        sqlx::query(
            "UPDATE external_objects SET refresh_started_at = ?, \
                refresh_token = ?, updated_at = ? \
             WHERE company_id = ? AND id = ?",
        )
        .bind(&at_text)
        .bind(token.to_string())
        .bind(&at_text)
        .bind(cid.to_string())
        .bind(id.to_string())
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(ExternalRefreshClaim::Claimed {
            object: project_object(&fields, &at_text),
            token,
        })
    }
}

fn snapshot_text(snapshot: &Value, key: &str) -> Option<String> {
    snapshot.get(key).and_then(Value::as_str).map(str::to_owned)
}

fn snapshot_bool(snapshot: &Value, key: &str) -> Option<bool> {
    snapshot.get(key).and_then(Value::as_bool)
}

impl Store {
    /// Complete a claimed refresh. Only the lease holder's write
    /// applies; a vanished link clears the lease and returns `None`,
    /// a superseded lease returns the current object with `false`.
    pub async fn complete_external_refresh(
        &self,
        cid: Uuid,
        issue: Uuid,
        id: Uuid,
        token: Uuid,
        at: OffsetDateTime,
        outcome: &ExternalRefreshOutcome,
        actor: &ExternalRefreshActor<'_>,
    ) -> StoreResult<Option<(Value, bool)>> {
        let mut tx = self.begin_write().await?;
        let at_text = fmt_time(at);
        let locked =
            sqlx::query("UPDATE external_objects SET id = id WHERE company_id = ? AND id = ?")
                .bind(cid.to_string())
                .bind(id.to_string())
                .execute(&mut *tx)
                .await?;
        if locked.rows_affected() == 0 {
            return Ok(None);
        }
        let object_sql = format!(
            "SELECT {OBJECT_COLUMNS_PLAIN}, \
                    (SELECT COUNT(*) FROM external_object_mentions m \
                     WHERE m.company_id = ? AND m.source_issue_id = ? \
                       AND m.object_id = external_objects.id \
                       AND (m.source_kind <> 'comment' OR EXISTS ( \
                         SELECT 1 FROM issue_comments c \
                         WHERE c.id = m.source_record_id \
                           AND c.company_id = m.company_id \
                           AND c.issue_id = m.source_issue_id \
                           AND c.deleted_at IS NULL)) \
                       AND (m.source_kind <> 'document' OR EXISTS ( \
                         SELECT 1 FROM issue_documents d \
                         WHERE d.document_id = m.source_record_id \
                           AND d.key = m.document_key \
                           AND d.issue_id = m.source_issue_id \
                           AND d.company_id = m.company_id))) AS link_count \
             FROM external_objects WHERE company_id = ? AND id = ?"
        );
        let row = sqlx::query(sqlx::AssertSqlSafe(object_sql))
            .bind(cid.to_string())
            .bind(issue.to_string())
            .bind(cid.to_string())
            .bind(id.to_string())
            .fetch_one(&mut *tx)
            .await?;
        let fields = fields_from(&row, "")?;
        let token_text = token.to_string();
        if int(&row, "link_count")? == 0 {
            sqlx::query(
                "UPDATE external_objects SET refresh_started_at = NULL, \
                    refresh_token = NULL, updated_at = ? \
                 WHERE company_id = ? AND id = ? AND refresh_token = ?",
            )
            .bind(&at_text)
            .bind(cid.to_string())
            .bind(id.to_string())
            .bind(&token_text)
            .execute(&mut *tx)
            .await?;
            tx.commit().await?;
            return Ok(None);
        }
        if opt_text(&row, "refresh_token")?.as_deref() != Some(token_text.as_str()) {
            return Ok(Some((project_object(&fields, &at_text), false)));
        }
        let plus = |secs: i64| fmt_time(at + time::Duration::seconds(secs));
        match outcome {
            ExternalRefreshOutcome::NoResolver => {
                let liveness = if fields.is_terminal {
                    fields.liveness.clone()
                } else if fields.liveness == "fresh"
                    && fields
                        .next_refresh_at
                        .as_deref()
                        .is_some_and(|next| next <= at_text.as_str())
                {
                    "stale".to_owned()
                } else {
                    fields.liveness.clone()
                };
                sqlx::query(
                    "UPDATE external_objects SET liveness = ?, \
                        next_refresh_at = ?, refresh_started_at = NULL, \
                        refresh_token = NULL, updated_at = ? \
                     WHERE company_id = ? AND id = ? AND refresh_token = ?",
                )
                .bind(&liveness)
                .bind(plus(300))
                .bind(&at_text)
                .bind(cid.to_string())
                .bind(id.to_string())
                .bind(&token_text)
                .execute(&mut *tx)
                .await?;
            }
            ExternalRefreshOutcome::Failed {
                liveness,
                error_code,
                error_message,
                retry_after_secs,
            } => {
                sqlx::query(
                    "UPDATE external_objects SET liveness = ?, is_terminal = 0, \
                        last_error_at = ?, last_error_code = ?, \
                        last_error_message = ?, next_refresh_at = ?, \
                        refresh_started_at = NULL, refresh_token = NULL, \
                        updated_at = ? \
                     WHERE company_id = ? AND id = ? AND refresh_token = ?",
                )
                .bind(liveness)
                .bind(&at_text)
                .bind(error_code)
                .bind(error_message)
                .bind(plus(i64::from(*retry_after_secs)))
                .bind(&at_text)
                .bind(cid.to_string())
                .bind(id.to_string())
                .bind(&token_text)
                .execute(&mut *tx)
                .await?;
            }
            ExternalRefreshOutcome::Resolved(snapshot) => {
                let pick_text = |key: &str, previous: &Option<String>| {
                    snapshot_text(snapshot, key).or_else(|| previous.clone())
                };
                let new_status_key = pick_text("statusKey", &fields.status_key);
                let new_status_label = pick_text("statusLabel", &fields.status_label);
                let new_status_icon = pick_text("statusIconKey", &fields.status_icon_key);
                let new_category = snapshot_text(snapshot, "statusCategory")
                    .unwrap_or_else(|| fields.status_category.clone());
                let new_tone = snapshot_text(snapshot, "statusTone")
                    .unwrap_or_else(|| fields.status_tone.clone());
                let new_terminal =
                    snapshot_bool(snapshot, "isTerminal").unwrap_or(fields.is_terminal);
                let changed = new_status_key != fields.status_key
                    || new_status_label != fields.status_label
                    || new_status_icon != fields.status_icon_key
                    || new_category != fields.status_category
                    || new_tone != fields.status_tone
                    || new_terminal != fields.is_terminal;
                let new_data = match snapshot.get("data") {
                    Some(data) if data.is_object() => {
                        serde_json::to_string(data).unwrap_or_else(|_| fields.data_json.clone())
                    }
                    _ => fields.data_json.clone(),
                };
                let new_display_key = pick_text("displayKey", &fields.display_key);
                let new_icon_key = pick_text("iconKey", &fields.icon_key);
                let new_display_title = pick_text("displayTitle", &fields.display_title);
                let new_remote = pick_text("remoteVersion", &fields.remote_version);
                let new_etag = pick_text("etag", &fields.etag);
                let new_changed_at = if changed {
                    Some(at_text.clone())
                } else {
                    fields.last_changed_at.clone()
                };
                sqlx::query(
                    "UPDATE external_objects SET display_key = ?, icon_key = ?, \
                        display_title = ?, status_key = ?, status_label = ?, \
                        status_icon_key = ?, status_category = ?, status_tone = ?, \
                        is_terminal = ?, data_json = ?, remote_version = ?, \
                        etag = ?, liveness = 'fresh', last_resolved_at = ?, \
                        last_error_at = NULL, last_error_code = NULL, \
                        last_error_message = NULL, last_changed_at = ?, \
                        next_refresh_at = ?, refresh_started_at = NULL, \
                        refresh_token = NULL, updated_at = ? \
                     WHERE company_id = ? AND id = ? AND refresh_token = ?",
                )
                .bind(&new_display_key)
                .bind(&new_icon_key)
                .bind(&new_display_title)
                .bind(&new_status_key)
                .bind(&new_status_label)
                .bind(&new_status_icon)
                .bind(&new_category)
                .bind(&new_tone)
                .bind(if new_terminal { 1 } else { 0 })
                .bind(&new_data)
                .bind(&new_remote)
                .bind(&new_etag)
                .bind(&at_text)
                .bind(&new_changed_at)
                .bind(plus(300))
                .bind(&at_text)
                .bind(cid.to_string())
                .bind(id.to_string())
                .bind(&token_text)
                .execute(&mut *tx)
                .await?;
                if changed {
                    let (actor_type, actor_id, agent_id, run_id) = match actor.agent_id {
                        Some(agent) => ("agent", agent.to_string(), Some(agent), actor.run_id),
                        None => ("user", actor.actor_id.to_owned(), None, None),
                    };
                    let details = paperclip_domain::redaction::redact_value(&json!({
                        "providerKey": fields.provider_key,
                        "objectType": fields.object_type,
                        "statusCategory": new_category,
                        "statusLabel": new_status_label,
                        "_previous": {
                            "statusCategory": fields.status_category,
                            "statusLabel": fields.status_label,
                        },
                    }));
                    sqlx::query(
                        "INSERT INTO activity_log \
                             (id, company_id, actor_type, actor_id, action, \
                              entity_type, entity_id, agent_id, run_id, \
                              details, created_at) \
                         VALUES (?, ?, ?, ?, 'external_object.status_changed', \
                                 'external_object', ?, ?, ?, ?, ?)",
                    )
                    .bind(new_id().to_string())
                    .bind(cid.to_string())
                    .bind(actor_type)
                    .bind(&actor_id)
                    .bind(id.to_string())
                    .bind(agent_id.map(|value| value.to_string()))
                    .bind(run_id.map(|value| value.to_string()))
                    .bind(details.to_string())
                    .bind(&at_text)
                    .execute(&mut *tx)
                    .await?;
                }
            }
        }
        let refresh_sql = format!(
            "SELECT {OBJECT_COLUMNS_PLAIN} FROM external_objects \
             WHERE company_id = ? AND id = ?"
        );
        let fresh_row = sqlx::query(sqlx::AssertSqlSafe(refresh_sql))
            .bind(cid.to_string())
            .bind(id.to_string())
            .fetch_one(&mut *tx)
            .await?;
        let fresh = fields_from(&fresh_row, "")?;
        tx.commit().await?;
        Ok(Some((project_object(&fresh, &at_text), true)))
    }
}
