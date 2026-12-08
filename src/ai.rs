//! Cliente de API de IA compatible con OpenAI.
//! Nunca debe incluirse la API key en mensajes de error ni logs.

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use thiserror::Error;

use crate::models::{AiProvider, AppConfig, CandidateSegment, ClipSuggestion};

#[derive(Debug, Error)]
pub enum AiError {
    #[error("falta la API key; configúrala en los ajustes")]
    MissingApiKey,
    #[error("configuración de IA no válida: {0}")]
    InvalidConfig(String),
    #[error("la API rechazó las credenciales (no autorizado); revisa tu API key")]
    Unauthorized,
    #[error("la API indica demasiadas peticiones (límite de uso); inténtalo más tarde")]
    RateLimited,
    #[error("error de red: {0}")]
    Network(String),
    #[error("la API respondió con error HTTP {status}: {body}")]
    Http { status: u16, body: String },
    #[error("respuesta de la API no válida: {0}")]
    BadResponse(String),
    #[error("Tu proveedor no ofrece transcripción")]
    TranscriptionUnsupported,
    #[error(
        "El modelo «{model}» no existe o ya no está disponible en tu proveedor. Elige otro en Configuración → Modelo{}",
        suggestions_suffix(.available)
    )]
    ModelNotFound {
        model: String,
        available: Vec<String>,
    },
    #[error("operación cancelada")]
    Cancelled,
}

/// Sufijo " (p. ej.: a, b, c)" o cadena vacía si no hay modelos conocidos.
fn suggestions_suffix(available: &[String]) -> String {
    if available.is_empty() {
        String::new()
    } else {
        format!(" (p. ej.: {})", available.join(", "))
    }
}

/// Máximo de modelos alternativos que se incluyen en `ModelNotFound`.
const MAX_SUGGESTED_MODELS: usize = 8;

/// Indica si la respuesta de error significa "modelo inexistente".
fn is_model_not_found(status: u16, body: &str) -> bool {
    matches!(status, 400 | 404)
        && (body.contains("model_not_found") || body.contains("does not exist"))
}

/// Filtra ids que no sirven para chat (transcripción, voz, moderación) y ordena.
fn filter_chat_models(mut ids: Vec<String>) -> Vec<String> {
    const EXCLUDED: [&str; 6] = [
        "whisper",
        "tts",
        "guard",
        "prompt-guard",
        "orpheus",
        "playai",
    ];
    ids.retain(|id| {
        let l = id.to_lowercase();
        !EXCLUDED.iter().any(|x| l.contains(x))
    });
    ids.sort();
    ids.dedup();
    ids
}

/// Extrae `data[].id` de la respuesta de `GET /models`.
fn parse_model_ids(body: &str) -> Result<Vec<String>, AiError> {
    let v: Value = serde_json::from_str(body)
        .map_err(|_| AiError::BadResponse("la lista de modelos no es JSON".into()))?;
    let data = v
        .get("data")
        .and_then(Value::as_array)
        .ok_or_else(|| AiError::BadResponse("la lista de modelos no contiene \"data\"".into()))?;
    Ok(data
        .iter()
        .filter_map(|m| m.get("id").and_then(Value::as_str))
        .map(str::to_string)
        .collect())
}

fn fetch_model_ids(cfg: &AppConfig) -> Result<Vec<String>, AiError> {
    let key = cfg.api_key.trim();
    if key.is_empty() {
        return Err(AiError::MissingApiKey);
    }
    if cfg.base_url.trim().is_empty() {
        return Err(AiError::InvalidConfig("falta la URL base".into()));
    }
    let url = format!("{}/models", base(cfg));
    let mut resp = agent()
        .get(&url)
        .header("Authorization", format!("Bearer {key}"))
        .call()
        .map_err(map_transport)?;
    let status = resp.status().as_u16();
    let text = resp.body_mut().read_to_string().map_err(map_transport)?;
    check_status(status, &text)?;
    parse_model_ids(&text)
}

/// Lista los modelos de chat del proveedor (GET `{base}/models`), ordenados.
pub fn list_models(cfg: &AppConfig) -> Result<Vec<String>, AiError> {
    fetch_model_ids(cfg).map(filter_chat_models)
}

/// Lista los modelos de transcripción (los que contienen "whisper"), ordenados.
pub fn list_transcription_models(cfg: &AppConfig) -> Result<Vec<String>, AiError> {
    let mut ids: Vec<String> = fetch_model_ids(cfg)?
        .into_iter()
        .filter(|id| id.to_lowercase().contains("whisper"))
        .collect();
    ids.sort();
    ids.dedup();
    Ok(ids)
}

const SYSTEM_PROMPT: &str = "Eres un editor de clips para streamers que están empezando. \
Recibes segmentos candidatos detectados por métricas de audio (picos de volumen y energía \
frente al nivel base: risas, gritos, reacciones, momentos intensos). No ves el vídeo.\n\
Algunos candidatos traen el campo transcript: lo que se dijo en ese tramo (voz del streamer y \
anunciador del juego). Úsalo para priorizar jugadas destacadas (pentakill, quadrakill, ace, \
clutch, risas, gritos, reacciones) por encima de candidatos solo con volumen alto, y para \
escribir títulos concretos basados en lo dicho. No inventes lo que no aparece en el transcript; \
sin transcript, usa títulos genéricos pero llamativos.\n\
Algunos candidatos traen el campo event: es un HECHO del juego detectado leyendo el marcador de \
League of Legends (por ejemplo \"Triple kill (7/2/3)\", \"Kill (5/1/0)\" o \"Muerte (5/2/0)\"), no una \
suposición. Los candidatos con event de kill o multikill (doble, triple, cuádruple, pentakill) son \
la prioridad: inclúyelos antes que los candidatos solo de audio, sobre todo los multikills. Las \
muertes solo si sobra espacio o hay una reacción clara. Basa el título en el evento (\"Triple kill con ...\", \
\"Kill a ...\") sin inventar campeones, rivales ni objetivos que no consten en el transcript.\n\
Elige los mejores clips, hasta max_clips, priorizando score alto y picos marcados (peak_db muy por encima de baseline_db). \
Evita clips que se solapen entre sí. Puedes ajustar ligeramente start/end, pero siempre dentro del rango \
del candidato (±5 s) y respetando min_clip_sec y max_clip_sec de duración.\n\
Escribe títulos cortos (máximo 60 caracteres), atractivos y en español, por ejemplo \
\"¡PENTAKILL en la pelea del Barón!\" (solo si el transcript lo respalda) o \
\"Reacción explosiva al minuto 12\". El campo reason debe ser breve: explica la métrica que justifica \
el clip y, si hay transcript, puede citar brevemente lo dicho.\n\
Responde SOLO con un objeto JSON, sin texto adicional, con este formato: \
{\"clips\":[{\"start_sec\":number,\"end_sec\":number,\"title\":string,\"reason\":string}]}";

/// Máximo de caracteres de transcript por candidato que se envían a la IA.
const MAX_TRANSCRIPT_CHARS: usize = 400;

fn agent() -> ureq::Agent {
    ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs(90)))
        .timeout_connect(Some(Duration::from_secs(10)))
        .http_status_as_error(false)
        .build()
        .into()
}

fn map_transport(e: ureq::Error) -> AiError {
    let msg = match e {
        ureq::Error::Timeout(_) => {
            "se agotó el tiempo de espera; comprueba tu conexión e inténtalo de nuevo".to_string()
        }
        ureq::Error::HostNotFound => {
            "no se encontró el servidor; revisa la URL base y tu conexión".to_string()
        }
        ureq::Error::ConnectionFailed => {
            "no se pudo conectar con el servidor; revisa la URL base y tu conexión".to_string()
        }
        other => format!("no se pudo completar la petición ({other})"),
    };
    AiError::Network(msg)
}

fn truncate_chars(s: &str, max: usize) -> String {
    s.chars().take(max).collect()
}

fn check_status(status: u16, body: &str) -> Result<(), AiError> {
    match status {
        200..=299 => Ok(()),
        401 | 403 => Err(AiError::Unauthorized),
        429 => Err(AiError::RateLimited),
        _ => Err(AiError::Http {
            status,
            body: truncate_chars(body, 500),
        }),
    }
}

fn base(cfg: &AppConfig) -> String {
    cfg.base_url.trim().trim_end_matches('/').to_string()
}

fn post_json(
    agent: &ureq::Agent,
    url: &str,
    key: &str,
    body: &Value,
) -> Result<(u16, String), AiError> {
    let mut resp = agent
        .post(url)
        .header("Authorization", format!("Bearer {key}"))
        .send_json(body)
        .map_err(map_transport)?;
    let status = resp.status().as_u16();
    let text = resp.body_mut().read_to_string().map_err(map_transport)?;
    Ok((status, text))
}

pub fn select_clips(
    cfg: &AppConfig,
    video_duration_sec: f64,
    candidates: &[CandidateSegment],
) -> Result<Vec<ClipSuggestion>, AiError> {
    let key = cfg.api_key.trim();
    if key.is_empty() {
        return Err(AiError::MissingApiKey);
    }
    if cfg.base_url.trim().is_empty() {
        return Err(AiError::InvalidConfig("falta la URL base".into()));
    }
    if cfg.model.trim().is_empty() {
        return Err(AiError::InvalidConfig("falta el modelo".into()));
    }
    if candidates.is_empty() {
        return Ok(vec![]);
    }

    // Los transcripts se recortan para no inflar el prompt.
    let candidates: Vec<CandidateSegment> = candidates
        .iter()
        .map(|c| {
            let mut c = c.clone();
            c.transcript = c
                .transcript
                .map(|t| truncate_chars(t.trim(), MAX_TRANSCRIPT_CHARS));
            c
        })
        .collect();
    let summary = json!({
        "video_duration_sec": video_duration_sec,
        "max_clips": cfg.max_clips,
        "min_clip_sec": cfg.analysis.min_clip_sec,
        "max_clip_sec": cfg.analysis.max_clip_sec,
        "candidates": candidates,
    });
    let user_msg = serde_json::to_string(&summary)
        .map_err(|_| AiError::InvalidConfig("no se pudo serializar la petición".into()))?;

    let mut body = json!({
        "model": cfg.model.trim(),
        "temperature": 0.4,
        "response_format": {"type": "json_object"},
        "messages": [
            {"role": "system", "content": SYSTEM_PROMPT},
            {"role": "user", "content": user_msg},
        ],
    });

    // Los modelos gpt-oss razonan; con esfuerzo bajo responden más rápido y barato.
    if cfg.model.trim().starts_with("openai/gpt-oss")
        && let Some(obj) = body.as_object_mut()
    {
        obj.insert("reasoning_effort".into(), json!("low"));
    }

    let url = format!("{}/chat/completions", base(cfg));
    let agent = agent();
    let (mut status, mut text) = post_json(&agent, &url, key, &body)?;
    if status == 400
        && !is_model_not_found(status, &text)
        && (text.contains("response_format") || text.to_lowercase().contains("json"))
        && let Some(obj) = body.as_object_mut()
    {
        obj.remove("response_format");
        (status, text) = post_json(&agent, &url, key, &body)?;
    }
    if is_model_not_found(status, &text) {
        let mut available = list_models(cfg).unwrap_or_default();
        available.truncate(MAX_SUGGESTED_MODELS);
        return Err(AiError::ModelNotFound {
            model: cfg.model.trim().to_string(),
            available,
        });
    }
    check_status(status, &text)?;

    let v: Value = serde_json::from_str(&text)
        .map_err(|_| AiError::BadResponse("la respuesta de la API no es JSON".into()))?;
    parse_chat_content(&v).and_then(|content| parse_suggestions(content, video_duration_sec, cfg))
}

/// Toma solo `choices[0].message.content` (ignora `reasoning` y similares).
fn parse_chat_content(v: &Value) -> Result<&str, AiError> {
    let content = v
        .pointer("/choices/0/message/content")
        .and_then(Value::as_str)
        .ok_or_else(|| {
            AiError::BadResponse("la respuesta no contiene choices[0].message.content".into())
        })?;
    if content.trim().is_empty() {
        return Err(AiError::BadResponse(
            "el modelo devolvió una respuesta vacía; prueba con otro modelo".into(),
        ));
    }
    Ok(content)
}

/// Cuerpo `multipart/form-data`: campos de texto y un archivo (el último).
fn build_multipart(
    boundary: &str,
    fields: &[(&str, &str)],
    file_field: &str,
    file_name: &str,
    file_content_type: &str,
    file_bytes: &[u8],
) -> Vec<u8> {
    let mut body = Vec::with_capacity(file_bytes.len() + 1024);
    for (name, value) in fields {
        body.extend_from_slice(
            format!(
                "--{boundary}\r\nContent-Disposition: form-data; name=\"{name}\"\r\n\r\n{value}\r\n"
            )
            .as_bytes(),
        );
    }
    body.extend_from_slice(
        format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"{file_field}\"; filename=\"{file_name}\"\r\nContent-Type: {file_content_type}\r\n\r\n"
        )
        .as_bytes(),
    );
    body.extend_from_slice(file_bytes);
    body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
    body
}

fn random_boundary() -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    format!("----StreamClipper{:x}{:x}", nanos, std::process::id())
}

/// Extrae el texto de `{"text": "..."}`.
fn parse_transcription(body: &str) -> Result<String, AiError> {
    let v: Value = serde_json::from_str(body)
        .map_err(|_| AiError::BadResponse("la respuesta de transcripción no es JSON".into()))?;
    v.get("text")
        .and_then(Value::as_str)
        .map(|t| t.trim().to_string())
        .ok_or_else(|| AiError::BadResponse("la respuesta no contiene el campo text".into()))
}

/// Espera `dur` comprobando la cancelación cada 100 ms.
fn sleep_cancellable(dur: Duration, cancel: &AtomicBool) -> Result<(), AiError> {
    let end = Instant::now() + dur;
    while Instant::now() < end {
        if cancel.load(Ordering::Relaxed) {
            return Err(AiError::Cancelled);
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    if cancel.load(Ordering::Relaxed) {
        return Err(AiError::Cancelled);
    }
    Ok(())
}

const TRANSCRIBE_ATTEMPTS: u32 = 3;
const MAX_RETRY_WAIT_SEC: u64 = 30;

/// Transcribe un archivo de audio con `{base}/audio/transcriptions` (Whisper).
/// Reintenta hasta 3 veces ante 429, respetando `retry-after` si existe.
pub fn transcribe(
    cfg: &AppConfig,
    audio_path: &Path,
    cancel: &AtomicBool,
) -> Result<String, AiError> {
    let key = cfg.api_key.trim();
    if key.is_empty() {
        return Err(AiError::MissingApiKey);
    }
    if cfg.base_url.trim().is_empty() {
        return Err(AiError::InvalidConfig("falta la URL base".into()));
    }
    let model = cfg.transcription_model.trim();
    if model.is_empty() {
        return Err(AiError::InvalidConfig(
            "falta el modelo de transcripción".into(),
        ));
    }
    let bytes = std::fs::read(audio_path)
        .map_err(|e| AiError::InvalidConfig(format!("no se pudo leer el audio: {e}")))?;

    let language = cfg.transcription_language.trim();
    let keywords = cfg.transcription_keywords.trim();
    let mut fields: Vec<(&str, &str)> = vec![("model", model)];
    if !language.is_empty() {
        fields.push(("language", language));
    }
    if !keywords.is_empty() {
        fields.push(("prompt", keywords));
    }
    fields.push(("response_format", "json"));
    fields.push(("temperature", "0"));
    let boundary = random_boundary();
    let body = build_multipart(
        &boundary,
        &fields,
        "file",
        "segment.ogg",
        "audio/ogg",
        &bytes,
    );
    let content_type = format!("multipart/form-data; boundary={boundary}");

    let url = format!("{}/audio/transcriptions", base(cfg));
    let agent = agent();
    for attempt in 1..=TRANSCRIBE_ATTEMPTS {
        if cancel.load(Ordering::Relaxed) {
            return Err(AiError::Cancelled);
        }
        let mut resp = agent
            .post(&url)
            .header("Authorization", format!("Bearer {key}"))
            .header("Content-Type", &content_type)
            .send(&body[..])
            .map_err(map_transport)?;
        let status = resp.status().as_u16();
        let retry_after = resp
            .headers()
            .get("retry-after")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.trim().parse::<u64>().ok());
        let text = resp.body_mut().read_to_string().map_err(map_transport)?;
        if status == 429 && attempt < TRANSCRIBE_ATTEMPTS {
            let wait = retry_after
                .unwrap_or(1u64 << attempt)
                .min(MAX_RETRY_WAIT_SEC);
            sleep_cancellable(Duration::from_secs(wait), cancel)?;
            continue;
        }
        if status == 404 && cfg.provider == AiProvider::Custom {
            return Err(AiError::TranscriptionUnsupported);
        }
        check_status(status, &text)?;
        return parse_transcription(&text);
    }
    Err(AiError::RateLimited)
}

pub fn test_connection(cfg: &AppConfig) -> Result<(), AiError> {
    let key = cfg.api_key.trim();
    if key.is_empty() {
        return Err(AiError::MissingApiKey);
    }
    if cfg.base_url.trim().is_empty() {
        return Err(AiError::InvalidConfig("falta la URL base".into()));
    }
    let url = format!("{}/models", base(cfg));
    let mut resp = agent()
        .get(&url)
        .header("Authorization", format!("Bearer {key}"))
        .call()
        .map_err(map_transport)?;
    let status = resp.status().as_u16();
    let text = resp.body_mut().read_to_string().unwrap_or_default();
    check_status(status, &text)
}

fn strip_fences(s: &str) -> String {
    s.lines()
        .filter(|l| !l.trim_start().starts_with("```"))
        .collect::<Vec<_>>()
        .join("\n")
}

fn extract_json(content: &str) -> Option<&str> {
    let start = content.find(['{', '['])?;
    let close = if content[start..].starts_with('{') {
        '}'
    } else {
        ']'
    };
    let end = content.rfind(close)?;
    (end > start).then(|| &content[start..=end])
}

fn as_num(v: Option<&Value>) -> Option<f64> {
    match v? {
        Value::Number(n) => n.as_f64(),
        Value::String(s) => s.trim().replace(',', ".").parse().ok(),
        _ => None,
    }
    .filter(|x| x.is_finite())
}

fn as_text(v: Option<&Value>) -> String {
    v.and_then(Value::as_str).unwrap_or("").trim().to_string()
}

/// Interpreta y normaliza la respuesta del modelo.
fn parse_suggestions(
    content: &str,
    video_duration_sec: f64,
    cfg: &AppConfig,
) -> Result<Vec<ClipSuggestion>, AiError> {
    let cleaned = strip_fences(content);
    let json_str = extract_json(&cleaned)
        .ok_or_else(|| AiError::BadResponse("la IA no devolvió un JSON reconocible".into()))?;
    let value: Value = serde_json::from_str(json_str)
        .map_err(|_| AiError::BadResponse("el JSON devuelto por la IA no es válido".into()))?;
    let items = match &value {
        Value::Array(a) => a,
        Value::Object(o) => o
            .get("clips")
            .and_then(Value::as_array)
            .ok_or_else(|| AiError::BadResponse("el JSON no contiene la lista \"clips\"".into()))?,
        _ => return Err(AiError::BadResponse("formato de JSON inesperado".into())),
    };

    let dur = if video_duration_sec.is_finite() {
        video_duration_sec.max(0.0)
    } else {
        0.0
    };
    let min_len = cfg.analysis.min_clip_sec;
    let max_len = cfg.analysis.max_clip_sec;

    let mut out: Vec<ClipSuggestion> = Vec::new();
    for (i, item) in items.iter().enumerate() {
        let (Some(s), Some(e)) = (as_num(item.get("start_sec")), as_num(item.get("end_sec")))
        else {
            continue;
        };
        if s >= e {
            continue;
        }
        let mut start = s.clamp(0.0, dur);
        let mut end = e.clamp(0.0, dur);
        if start >= end {
            continue;
        }
        if end - start > max_len {
            end = start + max_len;
        }
        if end - start < min_len {
            end = (start + min_len).min(dur);
            if end - start < min_len {
                start = (end - min_len).max(0.0);
            }
        }
        let title = {
            let t = truncate_chars(as_text(item.get("title")).as_str(), 80);
            let t = t.trim().to_string();
            if t.is_empty() {
                format!("Clip {}", i + 1)
            } else {
                t
            }
        };
        let overlaps = out.iter().any(|p| {
            let ov = end.min(p.end_sec) - start.max(p.start_sec);
            let shorter = (end - start).min(p.end_sec - p.start_sec);
            ov > 0.5 * shorter
        });
        if overlaps {
            continue;
        }
        out.push(ClipSuggestion {
            start_sec: start,
            end_sec: end,
            title,
            reason: as_text(item.get("reason")),
        });
    }
    // Se respeta el orden de la IA (por relevancia) al recortar al máximo.
    out.truncate(cfg.max_clips as usize);
    out.sort_by(|a, b| a.start_sec.total_cmp(&b.start_sec));
    if out.is_empty() {
        return Err(AiError::BadResponse(
            "la IA no propuso ningún clip válido".into(),
        ));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg() -> AppConfig {
        AppConfig {
            api_key: "sk-secreta-123".into(),
            ..AppConfig::default()
        }
    }

    const CLEAN: &str = r#"{"clips":[{"start_sec":100,"end_sec":130,"title":"Uno","reason":"pico"},{"start_sec":10,"end_sec":40,"title":"Dos","reason":"risa"}]}"#;

    #[test]
    fn clean_json_sorted() {
        let r = parse_suggestions(CLEAN, 1000.0, &cfg()).unwrap();
        assert_eq!(r.len(), 2);
        assert_eq!(r[0].title, "Dos");
        assert_eq!(r[1].start_sec, 100.0);
    }

    #[test]
    fn fenced_json() {
        let c = format!("Aquí tienes:\n```json\n{CLEAN}\n```\nSuerte");
        assert_eq!(parse_suggestions(&c, 1000.0, &cfg()).unwrap().len(), 2);
    }

    #[test]
    fn direct_array_and_string_numbers() {
        let c = r#"[{"start_sec":"20","end_sec":"50.5","title":"  ","reason":"x"}]"#;
        let r = parse_suggestions(c, 1000.0, &cfg()).unwrap();
        assert_eq!(r[0].end_sec, 50.5);
        assert_eq!(r[0].title, "Clip 1");
    }

    #[test]
    fn garbage_is_error() {
        assert!(matches!(
            parse_suggestions("lo siento, no puedo", 100.0, &cfg()),
            Err(AiError::BadResponse(_))
        ));
        assert!(parse_suggestions("{\"otra\":1}", 100.0, &cfg()).is_err());
        assert!(parse_suggestions("{\"clips\":[]}", 100.0, &cfg()).is_err());
        assert!(parse_suggestions(r#"[{"start_sec":50,"end_sec":10}]"#, 100.0, &cfg()).is_err());
    }

    #[test]
    fn overlaps_removed() {
        let c = r#"{"clips":[{"start_sec":10,"end_sec":50,"title":"A"},{"start_sec":20,"end_sec":60,"title":"B"},{"start_sec":45,"end_sec":85,"title":"C"}]}"#;
        let r = parse_suggestions(c, 1000.0, &cfg()).unwrap();
        let t: Vec<_> = r.iter().map(|x| x.title.as_str()).collect();
        assert_eq!(t, ["A", "C"]);
    }

    #[test]
    fn duration_limits() {
        let c = r#"{"clips":[{"start_sec":0,"end_sec":200,"title":"Largo"},{"start_sec":300,"end_sec":305,"title":"Corto"},{"start_sec":-5,"end_sec":9999,"title":"Fuera"}]}"#;
        let r = parse_suggestions(c, 1000.0, &cfg()).unwrap();
        assert_eq!(r[0].end_sec, 60.0);
        assert_eq!(r[1].end_sec - r[1].start_sec, 15.0);
        // "Fuera": start 0 solapa con "Largo", se descarta
        assert_eq!(r.len(), 2);

        // extender más allá del final mueve start hacia atrás
        let c = r#"[{"start_sec":95,"end_sec":99,"title":"Final"}]"#;
        let r = parse_suggestions(c, 100.0, &cfg()).unwrap();
        assert_eq!(r[0].end_sec, 100.0);
        assert_eq!(r[0].start_sec, 85.0);
    }

    #[test]
    fn max_clips_and_long_title() {
        let mut c = cfg();
        c.max_clips = 2;
        let long = "x".repeat(200);
        let json = format!(
            r#"[{{"start_sec":0,"end_sec":20,"title":"{long}"}},{{"start_sec":100,"end_sec":120,"title":"b"}},{{"start_sec":200,"end_sec":220,"title":"c"}}]"#
        );
        let r = parse_suggestions(&json, 1000.0, &c).unwrap();
        assert_eq!(r.len(), 2);
        assert_eq!(r[0].title.chars().count(), 80);
    }

    fn many_clips_json(n: usize) -> String {
        let items: Vec<String> = (0..n)
            .map(|i| {
                let s = i * 100;
                format!(r#"{{"start_sec":{s},"end_sec":{},"title":"c{i}"}}"#, s + 20)
            })
            .collect();
        format!("[{}]", items.join(","))
    }

    #[test]
    fn forty_clips_are_kept() {
        let mut c = cfg();
        c.max_clips = 40;
        let r = parse_suggestions(&many_clips_json(40), 100_000.0, &c).unwrap();
        assert_eq!(r.len(), 40);
        // Más de lo permitido: se recorta al máximo conservando el orden de la IA.
        let r = parse_suggestions(&many_clips_json(45), 100_000.0, &c).unwrap();
        assert_eq!(r.len(), 40);
        assert_eq!(r[39].title, "c39");
    }

    #[test]
    fn prompt_has_no_fixed_clip_limit() {
        assert!(SYSTEM_PROMPT.contains("hasta max_clips"));
    }

    #[test]
    fn errors_do_not_leak_key() {
        let c = cfg();
        let errs = [
            AiError::MissingApiKey,
            AiError::InvalidConfig("x".into()),
            AiError::Unauthorized,
            AiError::RateLimited,
            AiError::Network("fallo".into()),
            AiError::Http {
                status: 500,
                body: "boom".into(),
            },
            AiError::BadResponse("mal".into()),
            AiError::TranscriptionUnsupported,
            AiError::ModelNotFound {
                model: "m".into(),
                available: vec!["a".into()],
            },
            AiError::Cancelled,
        ];
        for e in errs {
            assert!(!e.to_string().contains(&c.api_key));
            assert!(!format!("{e:?}").contains(&c.api_key));
        }
    }

    #[test]
    fn multipart_body_layout() {
        let audio = [0u8, 1, 2, 255, 254, b'\r', b'\n'];
        let body = build_multipart(
            "BOUND",
            &[("model", "whisper-1"), ("language", "es")],
            "file",
            "segment.ogg",
            "audio/ogg",
            &audio,
        );
        let text = String::from_utf8_lossy(&body);
        assert!(text.starts_with("--BOUND\r\n"));
        assert!(text.contains("name=\"model\"\r\n\r\nwhisper-1\r\n"));
        assert!(text.contains("name=\"language\"\r\n\r\nes\r\n"));
        assert!(text.contains(
            "name=\"file\"; filename=\"segment.ogg\"\r\nContent-Type: audio/ogg\r\n\r\n"
        ));
        assert!(text.ends_with("\r\n--BOUND--\r\n"));
        // Los bytes del archivo van intactos entre cabecera y cierre.
        assert!(body.windows(audio.len()).any(|w| w == audio));
        assert_eq!(text.matches("--BOUND\r\n").count(), 3);
    }

    #[test]
    fn boundaries_are_valid_and_vary() {
        let b = random_boundary();
        assert!(!b.is_empty() && b.len() <= 70);
        assert!(b.chars().all(|c| c.is_ascii_alphanumeric() || c == '-'));
    }

    #[test]
    fn transcription_response_parsing() {
        assert_eq!(
            parse_transcription(r#"{"text":"  ¡Pentakill! "}"#).unwrap_or_default(),
            "¡Pentakill!"
        );
        assert_eq!(
            parse_transcription(r#"{"text":""}"#).unwrap_or_default(),
            ""
        );
        assert!(matches!(
            parse_transcription("no json"),
            Err(AiError::BadResponse(_))
        ));
        assert!(matches!(
            parse_transcription(r#"{"otro":1}"#),
            Err(AiError::BadResponse(_))
        ));
    }

    #[test]
    fn transcribe_validates_before_network() {
        let cancel = AtomicBool::new(false);
        let mut c = cfg();
        c.api_key = " ".into();
        assert!(matches!(
            transcribe(&c, Path::new("x.ogg"), &cancel),
            Err(AiError::MissingApiKey)
        ));
        let mut c = cfg();
        c.transcription_model = String::new();
        assert!(matches!(
            transcribe(&c, Path::new("x.ogg"), &cancel),
            Err(AiError::InvalidConfig(_))
        ));
        // Un archivo inexistente falla sin red y sin filtrar la key.
        let err = transcribe(&cfg(), Path::new("no_existe_xyz.ogg"), &cancel)
            .err()
            .map(|e| e.to_string())
            .unwrap_or_default();
        assert!(!err.is_empty() && !err.contains("sk-secreta-123"));
    }

    #[test]
    fn cancellable_sleep_stops() {
        let cancel = AtomicBool::new(true);
        assert!(matches!(
            sleep_cancellable(Duration::from_secs(5), &cancel),
            Err(AiError::Cancelled)
        ));
    }

    #[test]
    fn model_not_found_detection() {
        let body = r#"{"error":{"message":"The model `x` does not exist or you do not have access to it.","code":"model_not_found"}}"#;
        assert!(is_model_not_found(404, body));
        assert!(is_model_not_found(400, body));
        assert!(!is_model_not_found(500, body));
        assert!(!is_model_not_found(404, "not found"));
    }

    #[test]
    fn model_not_found_display() {
        let e = AiError::ModelNotFound {
            model: "viejo".into(),
            available: vec!["a".into(), "b".into(), "c".into()],
        };
        assert_eq!(
            e.to_string(),
            "El modelo «viejo» no existe o ya no está disponible en tu proveedor. Elige otro en Configuración → Modelo (p. ej.: a, b, c)"
        );
        let e = AiError::ModelNotFound {
            model: "viejo".into(),
            available: vec![],
        };
        assert!(e.to_string().ends_with("Configuración → Modelo"));
    }

    #[test]
    fn models_parsing_and_filtering() {
        let body = r#"{"object":"list","data":[{"id":"whisper-large-v3"},{"id":"openai/gpt-oss-120b"},{"id":"meta-llama/llama-prompt-guard-2-22m"},{"id":"canopylabs/orpheus-v1-english"},{"id":"playai-tts"},{"id":"qwen/qwen3.6-27b"},{"id":"openai/gpt-oss-120b"}]}"#;
        let ids = parse_model_ids(body).unwrap();
        assert_eq!(ids.len(), 7);
        assert_eq!(
            filter_chat_models(ids),
            ["openai/gpt-oss-120b", "qwen/qwen3.6-27b"]
        );
        assert!(parse_model_ids("no json").is_err());
        assert!(parse_model_ids(r#"{"x":1}"#).is_err());
    }

    #[test]
    fn chat_content_ignores_reasoning_and_rejects_empty() {
        let v: Value = serde_json::from_str(
            r#"{"choices":[{"message":{"reasoning":"pienso...","content":"{\"clips\":[]}"}}]}"#,
        )
        .unwrap();
        assert_eq!(parse_chat_content(&v).unwrap(), "{\"clips\":[]}");
        let v: Value = serde_json::from_str(
            r#"{"choices":[{"message":{"reasoning":"solo razono","content":""}}]}"#,
        )
        .unwrap();
        assert!(matches!(
            parse_chat_content(&v),
            Err(AiError::BadResponse(_))
        ));
        let v: Value = serde_json::from_str(r#"{"choices":[{"message":{}}]}"#).unwrap();
        assert!(matches!(
            parse_chat_content(&v),
            Err(AiError::BadResponse(_))
        ));
    }

    #[test]
    fn status_mapping() {
        assert!(check_status(200, "").is_ok());
        assert!(matches!(check_status(401, ""), Err(AiError::Unauthorized)));
        assert!(matches!(check_status(403, ""), Err(AiError::Unauthorized)));
        assert!(matches!(check_status(429, ""), Err(AiError::RateLimited)));
        match check_status(500, &"a".repeat(900)) {
            Err(AiError::Http { status: 500, body }) => assert_eq!(body.len(), 500),
            _ => panic!("esperaba Http"),
        }
    }
}
