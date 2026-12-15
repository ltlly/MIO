use std::io::Read;

use anyhow::{Context, Result, bail, ensure};
use base64::{Engine as _, engine::general_purpose::STANDARD as B64_STANDARD};
use flate2::read::ZlibDecoder;
use rusqlite::{Connection, OptionalExtension, Transaction, params};
use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::{FlowId, FlowProvenance, Header, HttpRequest, HttpResponse, HttpVersion, ProvenanceActor, RequestProvenanceStep, ResponseProvenanceStep};

use super::{ProjectStore, body_codec, flows};

pub(in crate::store) const PREFIX: &str = "flow_provenance:";
const ZLIB_HEADER: &[u8; 2] = b"Z\x01";
const COMPACT_RAW_HEADER: &[u8; 2] = b"P\x02";
const COMPACT_ZSTD_HEADER: &[u8; 2] = b"P\x03";
const MIN_ZSTD_BYTES: usize = 64;
// Base64 expands a worst-case incompressible MAX_BODY (16 MiB) to ~21.3 MiB plus JSON framing.
const MAX_COMPRESSED_BYTES: usize = 24 * 1024 * 1024;
const MAX_DECOMPRESSED_BYTES: usize = 64 * 1024 * 1024;

mod b64_bytes {
    use super::*;

    pub fn serialize<S: Serializer>(bytes: &[u8], serializer: S) -> std::result::Result<S::Ok, S::Error> {
        serializer.serialize_str(&B64_STANDARD.encode(bytes))
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> std::result::Result<Vec<u8>, D::Error> {
        let encoded = String::deserialize(deserializer)?;
        B64_STANDARD.decode(&encoded).map_err(serde::de::Error::custom)
    }
}

mod b64_opt_bytes {
    use super::*;

    pub fn serialize<S: Serializer>(
        value: &Option<Vec<u8>>,
        serializer: S,
    ) -> std::result::Result<S::Ok, S::Error> {
        match value {
            Some(bytes) => serializer.serialize_some(&B64_STANDARD.encode(bytes)),
            None => serializer.serialize_none(),
        }
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> std::result::Result<Option<Vec<u8>>, D::Error> {
        let encoded = Option::<String>::deserialize(deserializer)?;
        encoded
            .map(|s| B64_STANDARD.decode(&s).map_err(serde::de::Error::custom))
            .transpose()
    }
}

#[derive(Serialize, Deserialize)]
struct CompactHeader {
    n: String,
    #[serde(with = "b64_bytes")]
    v: Vec<u8>,
}

impl From<&Header> for CompactHeader {
    fn from(h: &Header) -> Self {
        Self {
            n: h.name.clone(),
            v: h.value.clone(),
        }
    }
}

impl From<CompactHeader> for Header {
    fn from(h: CompactHeader) -> Self {
        Self {
            name: h.n,
            value: h.v,
        }
    }
}

#[derive(Serialize, Deserialize)]
struct CompactHttpRequest {
    m: String,
    u: String,
    v: HttpVersion,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    h: Vec<CompactHeader>,
    #[serde(default, skip_serializing_if = "Vec::is_empty", with = "b64_bytes")]
    b: Vec<u8>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    t: Vec<CompactHeader>,
}

impl From<&HttpRequest> for CompactHttpRequest {
    fn from(req: &HttpRequest) -> Self {
        Self {
            m: req.method.clone(),
            u: req.url.clone(),
            v: req.version,
            h: req.headers.iter().map(CompactHeader::from).collect(),
            b: req.body.clone(),
            t: req.trailers.iter().map(CompactHeader::from).collect(),
        }
    }
}

impl From<CompactHttpRequest> for HttpRequest {
    fn from(req: CompactHttpRequest) -> Self {
        Self {
            method: req.m,
            url: req.u,
            version: req.v,
            headers: req.h.into_iter().map(Header::from).collect(),
            body: req.b,
            trailers: req.t.into_iter().map(Header::from).collect(),
        }
    }
}

#[derive(Serialize, Deserialize)]
struct CompactHttpResponse {
    s: u16,
    v: HttpVersion,
    #[serde(default, skip_serializing_if = "Option::is_none", with = "b64_opt_bytes")]
    r: Option<Vec<u8>>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    h: Vec<CompactHeader>,
    #[serde(default, skip_serializing_if = "Vec::is_empty", with = "b64_bytes")]
    b: Vec<u8>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    t: Vec<CompactHeader>,
}

impl From<&HttpResponse> for CompactHttpResponse {
    fn from(resp: &HttpResponse) -> Self {
        Self {
            s: resp.status,
            v: resp.version,
            r: resp.reason_phrase.clone(),
            h: resp.headers.iter().map(CompactHeader::from).collect(),
            b: resp.body.clone(),
            t: resp.trailers.iter().map(CompactHeader::from).collect(),
        }
    }
}

impl From<CompactHttpResponse> for HttpResponse {
    fn from(resp: CompactHttpResponse) -> Self {
        Self {
            status: resp.s,
            version: resp.v,
            reason_phrase: resp.r,
            headers: resp.h.into_iter().map(Header::from).collect(),
            body: resp.b,
            trailers: resp.t.into_iter().map(Header::from).collect(),
        }
    }
}

#[derive(Serialize, Deserialize)]
enum CompactReqPayload {
    #[serde(rename = "s0")]
    Side0,
    #[serde(rename = "s2")]
    Side2,
    #[serde(rename = "i")]
    Inline(CompactHttpRequest),
}

#[derive(Serialize, Deserialize)]
enum CompactRespPayload {
    #[serde(rename = "s1")]
    Side1,
    #[serde(rename = "s3")]
    Side3,
    #[serde(rename = "i")]
    Inline(CompactHttpResponse),
}

#[derive(Serialize, Deserialize)]
struct CompactReqStep {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    l: Option<String>,
    a: ProvenanceActor,
    p: CompactReqPayload,
}

#[derive(Serialize, Deserialize)]
struct CompactRespStep {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    l: Option<String>,
    a: ProvenanceActor,
    p: CompactRespPayload,
}

#[derive(Serialize, Deserialize)]
struct CompactFlowProvenance {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    q: Vec<CompactReqStep>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    r: Vec<CompactRespStep>,
}

#[derive(Default)]
pub(in crate::store) struct MessageRefs<'a> {
    pub req_current: Option<&'a HttpRequest>,
    pub req_original: Option<&'a HttpRequest>,
    pub resp_current: Option<&'a HttpResponse>,
    pub resp_original: Option<&'a HttpResponse>,
}

pub(in crate::store) fn provenance_key(flow_id: FlowId) -> String {
    format!("{PREFIX}{flow_id}")
}

fn encode_compact_struct(compact: &CompactFlowProvenance) -> Result<Vec<u8>> {
    let json = serde_json::to_vec(compact)?;
    ensure!(
        json.len() <= MAX_DECOMPRESSED_BYTES,
        "修改溯源链 JSON 超过 64 MiB 限额"
    );
    let out = if json.len() >= MIN_ZSTD_BYTES {
        let compressed = body_codec::encode_zstd(&json)?;
        if compressed.len() < json.len() {
            let mut buf = Vec::with_capacity(2 + compressed.len());
            buf.extend_from_slice(COMPACT_ZSTD_HEADER);
            buf.extend_from_slice(&compressed);
            buf
        } else {
            let mut buf = Vec::with_capacity(2 + json.len());
            buf.extend_from_slice(COMPACT_RAW_HEADER);
            buf.extend_from_slice(&json);
            buf
        }
    } else {
        let mut buf = Vec::with_capacity(2 + json.len());
        buf.extend_from_slice(COMPACT_RAW_HEADER);
        buf.extend_from_slice(&json);
        buf
    };
    ensure!(
        out.len() <= MAX_COMPRESSED_BYTES,
        "修改溯源链编码超过 24 MiB 限额"
    );
    Ok(out)
}

pub(in crate::store) fn encode_compact_provenance(
    provenance: &FlowProvenance,
    refs: &MessageRefs<'_>,
) -> Result<Vec<u8>> {
    let q = provenance
        .request_steps
        .iter()
        .map(|step| {
            let p = if refs.req_original == Some(&step.request) {
                CompactReqPayload::Side2
            } else if refs.req_current == Some(&step.request) {
                CompactReqPayload::Side0
            } else {
                CompactReqPayload::Inline(CompactHttpRequest::from(&step.request))
            };
            let l = (step.label != step.actor.default_label()).then(|| step.label.clone());
            CompactReqStep {
                l,
                a: step.actor.clone(),
                p,
            }
        })
        .collect();
    let r = provenance
        .response_steps
        .iter()
        .map(|step| {
            let p = if refs.resp_original == Some(&step.response) {
                CompactRespPayload::Side3
            } else if refs.resp_current == Some(&step.response) {
                CompactRespPayload::Side1
            } else {
                CompactRespPayload::Inline(CompactHttpResponse::from(&step.response))
            };
            let l = (step.label != step.actor.default_label()).then(|| step.label.clone());
            CompactRespStep {
                l,
                a: step.actor.clone(),
                p,
            }
        })
        .collect();
    encode_compact_struct(&CompactFlowProvenance { q, r })
}

fn decode_compact_struct(bytes: &[u8]) -> Result<Option<CompactFlowProvenance>> {
    ensure!(
        bytes.len() <= MAX_COMPRESSED_BYTES,
        "修改溯源链数据超过 16 MiB 限额"
    );
    let json_bytes = if let Some(raw) = bytes.strip_prefix(COMPACT_RAW_HEADER) {
        ensure!(
            raw.len() <= MAX_DECOMPRESSED_BYTES,
            "修改溯源链 JSON 超过 64 MiB 限额"
        );
        std::borrow::Cow::Borrowed(raw)
    } else if let Some(compressed) = bytes.strip_prefix(COMPACT_ZSTD_HEADER) {
        std::borrow::Cow::Owned(body_codec::decode_zstd_bounded(
            compressed,
            MAX_DECOMPRESSED_BYTES,
            "修改溯源链",
        )?)
    } else {
        return Ok(None);
    };
    let compact: CompactFlowProvenance =
        serde_json::from_slice(&json_bytes).context("修改溯源链紧凑 JSON 损坏")?;
    Ok(Some(compact))
}

pub(in crate::store) fn decode_legacy_provenance(bytes: &[u8]) -> Result<FlowProvenance> {
    ensure!(
        bytes.len() <= MAX_COMPRESSED_BYTES,
        "修改溯源链数据超过 16 MiB 限额"
    );
    let json_bytes = if let Some(compressed) = bytes.strip_prefix(ZLIB_HEADER) {
        let mut decoded = Vec::new();
        ZlibDecoder::new(compressed)
            .take((MAX_DECOMPRESSED_BYTES + 1) as u64)
            .read_to_end(&mut decoded)
            .context("修改溯源链解压失败")?;
        ensure!(
            decoded.len() <= MAX_DECOMPRESSED_BYTES,
            "修改溯源链解压后超过 64 MiB 限额"
        );
        decoded
    } else if bytes.first() == Some(&b'{') {
        bytes.to_vec()
    } else {
        bail!("未知的修改溯源链编码格式");
    };
    let provenance: FlowProvenance =
        serde_json::from_slice(&json_bytes).context("修改溯源链 JSON 损坏")?;
    Ok(provenance)
}

fn resolve_compact_provenance(
    compact: CompactFlowProvenance,
    connection: &Connection,
    flow_id_str: &str,
    refs: &MessageRefs<'_>,
) -> Result<FlowProvenance> {
    let mut loaded_req0: Option<Option<HttpRequest>> = None;
    let mut loaded_req2: Option<Option<HttpRequest>> = None;
    let mut loaded_resp1: Option<Option<HttpResponse>> = None;
    let mut loaded_resp3: Option<Option<HttpResponse>> = None;

    let mut request_steps = Vec::with_capacity(compact.q.len());
    for step in compact.q {
        let request = match step.p {
            CompactReqPayload::Side0 => {
                if let Some(req) = refs.req_current {
                    req.clone()
                } else {
                    if loaded_req0.is_none() {
                        loaded_req0 = Some(
                            flows::read_message(connection, flow_id_str, 0)?
                                .map(flows::request_from_parts)
                                .transpose()?,
                        );
                    }
                    loaded_req0
                        .as_ref()
                        .and_then(Option::as_ref)
                        .context("修改溯源链引用的当前请求缺失")?
                        .clone()
                }
            }
            CompactReqPayload::Side2 => {
                if let Some(req) = refs.req_original {
                    req.clone()
                } else {
                    if loaded_req2.is_none() {
                        loaded_req2 = Some(
                            flows::read_message(connection, flow_id_str, 2)?
                                .map(flows::request_from_parts)
                                .transpose()?,
                        );
                    }
                    loaded_req2
                        .as_ref()
                        .and_then(Option::as_ref)
                        .context("修改溯源链引用的原始请求缺失")?
                        .clone()
                }
            }
            CompactReqPayload::Inline(req) => HttpRequest::from(req),
        };
        let label = step.l.unwrap_or_else(|| step.a.default_label());
        request_steps.push(RequestProvenanceStep {
            label,
            actor: step.a,
            request,
        });
    }

    let mut response_steps = Vec::with_capacity(compact.r.len());
    for step in compact.r {
        let response = match step.p {
            CompactRespPayload::Side1 => {
                if let Some(resp) = refs.resp_current {
                    resp.clone()
                } else {
                    if loaded_resp1.is_none() {
                        loaded_resp1 = Some(
                            flows::read_message(connection, flow_id_str, 1)?
                                .map(flows::response_from_parts)
                                .transpose()?,
                        );
                    }
                    loaded_resp1
                        .as_ref()
                        .and_then(Option::as_ref)
                        .context("修改溯源链引用的当前响应缺失")?
                        .clone()
                }
            }
            CompactRespPayload::Side3 => {
                if let Some(resp) = refs.resp_original {
                    resp.clone()
                } else {
                    if loaded_resp3.is_none() {
                        loaded_resp3 = Some(
                            flows::read_message(connection, flow_id_str, 3)?
                                .map(flows::response_from_parts)
                                .transpose()?,
                        );
                    }
                    loaded_resp3
                        .as_ref()
                        .and_then(Option::as_ref)
                        .context("修改溯源链引用的原始响应缺失")?
                        .clone()
                }
            }
            CompactRespPayload::Inline(resp) => HttpResponse::from(resp),
        };
        let label = step.l.unwrap_or_else(|| step.a.default_label());
        response_steps.push(ResponseProvenanceStep {
            label,
            actor: step.a,
            response,
        });
    }

    Ok(FlowProvenance {
        request_steps,
        response_steps,
    })
}

pub(in crate::store) fn read_raw_provenance_blob(
    connection: &Connection,
    flow_id: FlowId,
) -> Result<Option<Vec<u8>>> {
    let key = provenance_key(flow_id);
    let row: Option<(String, Option<Vec<u8>>)> = connection
        .query_row(
            "SELECT typeof(value),
                    CASE WHEN typeof(value)='blob' AND length(value)<=?2 THEN value END
             FROM metadata WHERE key=?1 COLLATE BINARY",
            params![&key, MAX_COMPRESSED_BYTES as i64],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    let Some((kind, blob)) = row else {
        return Ok(None);
    };
    ensure!(kind == "blob", "修改溯源链存储必须为 BLOB");
    let bytes = blob.context("修改溯源链记录超过 16 MiB 限额")?;
    Ok(Some(bytes))
}

pub(in crate::store) fn decode_provenance_with_refs(
    connection: &Connection,
    flow_id_str: &str,
    bytes: &[u8],
    refs: &MessageRefs<'_>,
) -> Result<FlowProvenance> {
    if let Some(compact) = decode_compact_struct(bytes)? {
        resolve_compact_provenance(compact, connection, flow_id_str, refs)
    } else {
        decode_legacy_provenance(bytes)
    }
}

pub(in crate::store) fn materialize_before_message_change(
    connection: &Connection,
    flow_id_str: &str,
    side: u8,
    incoming: Option<(&[u8], &[u8])>,
) -> Result<()> {
    if side > 3 {
        return Ok(());
    }
    let key = format!("{PREFIX}{flow_id_str}");
    let raw: Option<Vec<u8>> = connection
        .query_row(
            "SELECT CASE WHEN typeof(value)='blob' AND length(value)<=?2 THEN value END
             FROM main.metadata WHERE key=?1 COLLATE BINARY",
            params![&key, MAX_COMPRESSED_BYTES as i64],
            |row| row.get(0),
        )
        .optional()?
        .flatten();
    let Some(bytes) = raw else {
        return Ok(());
    };
    if !bytes.starts_with(COMPACT_RAW_HEADER) && !bytes.starts_with(COMPACT_ZSTD_HEADER) {
        return Ok(());
    }
    let Some(mut compact) = decode_compact_struct(&bytes)? else {
        return Ok(());
    };
    let referenced = match side {
        0 => compact.q.iter().any(|s| matches!(s.p, CompactReqPayload::Side0)),
        2 => compact.q.iter().any(|s| matches!(s.p, CompactReqPayload::Side2)),
        1 => compact.r.iter().any(|s| matches!(s.p, CompactRespPayload::Side1)),
        3 => compact.r.iter().any(|s| matches!(s.p, CompactRespPayload::Side3)),
        _ => false,
    };
    if !referenced {
        return Ok(());
    }
    let Some(existing_parts) = flows::read_message(connection, flow_id_str, side)? else {
        return Ok(());
    };
    match side {
        0 | 2 => {
            let existing = flows::request_from_parts(existing_parts)?;
            if let Some((new_head, new_body)) = incoming
                && let Ok(next) = flows::request_from_parts((new_head.to_vec(), new_body.to_vec()))
                && next == existing
            {
                return Ok(());
            }
            for step in &mut compact.q {
                let matches_side = matches!(
                    (&step.p, side),
                    (CompactReqPayload::Side0, 0) | (CompactReqPayload::Side2, 2)
                );
                if matches_side {
                    step.p = CompactReqPayload::Inline(CompactHttpRequest::from(&existing));
                }
            }
        }
        1 | 3 => {
            let existing = flows::response_from_parts(existing_parts)?;
            if let Some((new_head, new_body)) = incoming
                && let Ok(next) = flows::response_from_parts((new_head.to_vec(), new_body.to_vec()))
                && next == existing
            {
                return Ok(());
            }
            for step in &mut compact.r {
                let matches_side = matches!(
                    (&step.p, side),
                    (CompactRespPayload::Side1, 1) | (CompactRespPayload::Side3, 3)
                );
                if matches_side {
                    step.p = CompactRespPayload::Inline(CompactHttpResponse::from(&existing));
                }
            }
        }
        _ => unreachable!(),
    }
    let encoded = encode_compact_struct(&compact)?;
    connection.execute(
        "UPDATE main.metadata SET value=?2 WHERE key=?1 COLLATE BINARY",
        params![&key, encoded.as_slice()],
    )?;
    Ok(())
}

pub(in crate::store) fn write_flow_provenance(
    transaction: &Transaction<'_>,
    flow_id: FlowId,
    provenance: &FlowProvenance,
) -> Result<()> {
    ensure!(!flow_id.is_nil(), "修改溯源链 Flow ID 不能为空");
    let key = provenance_key(flow_id);
    if provenance.request_steps.len() < 2 && provenance.response_steps.len() < 2 {
        transaction.execute(
            "DELETE FROM main.metadata WHERE key=?1 COLLATE BINARY",
            [&key],
        )?;
        return Ok(());
    }
    let id_str = flow_id.to_string();
    let req_current = if !provenance.request_steps.is_empty() {
        flows::read_message(transaction, &id_str, 0)?
            .map(flows::request_from_parts)
            .transpose()?
    } else {
        None
    };
    let req_original = if !provenance.request_steps.is_empty() {
        flows::read_message(transaction, &id_str, 2)?
            .map(flows::request_from_parts)
            .transpose()?
    } else {
        None
    };
    let resp_current = if !provenance.response_steps.is_empty() {
        flows::read_message(transaction, &id_str, 1)?
            .map(flows::response_from_parts)
            .transpose()?
    } else {
        None
    };
    let resp_original = if !provenance.response_steps.is_empty() {
        flows::read_message(transaction, &id_str, 3)?
            .map(flows::response_from_parts)
            .transpose()?
    } else {
        None
    };
    let refs = MessageRefs {
        req_current: req_current.as_ref(),
        req_original: req_original.as_ref(),
        resp_current: resp_current.as_ref(),
        resp_original: resp_original.as_ref(),
    };
    let encoded = encode_compact_provenance(provenance, &refs)?;
    transaction.execute(
        "INSERT INTO main.metadata(key, value) VALUES(?1, ?2)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        params![&key, encoded.as_slice()],
    )?;
    Ok(())
}

pub(in crate::store) fn remove_flow_provenance(
    transaction: &Transaction<'_>,
    flow_ids: &[FlowId],
) -> Result<()> {
    if flow_ids.is_empty() {
        return Ok(());
    }
    let mut stmt = transaction.prepare("DELETE FROM main.metadata WHERE key=?1 COLLATE BINARY")?;
    for &id in flow_ids {
        stmt.execute([provenance_key(id)])?;
    }
    Ok(())
}

impl super::FlowsRepo<&mut ProjectStore> {
    pub(crate) fn put_provenance(
        &mut self,
        flow_id: FlowId,
        provenance: &FlowProvenance,
    ) -> Result<()> {
        self.0.intruder().reject_session_flow_write(flow_id)?;
        let before_tc = super::query_total_changes(&self.0.connection)?;
        let tx = self.0.connection.transaction()?;
        write_flow_provenance(&tx, flow_id, provenance)?;
        tx.commit()?;
        self.0.advance_workspace_cache_changes(before_tc)?;
        self.0.record_non_proxy_history_changes(before_tc)?;
        Ok(())
    }
}
