//! Cliente de API de IA compatible con OpenAI.
//! Nunca debe incluirse la API key en mensajes de error ni logs.

use std::time::Duration;

use serde_json::{Value, json};
use thiserror::Error;

use crate::models::{AppConfig, CandidateSegment, ClipSuggestion};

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
}

const SYSTEM_PROMPT: &str = "Eres un editor de clips para streamers que están empezando. \
Recibes segmentos candidatos detectados SOLO por métricas de audio (picos de volumen y energía \
frente al nivel base: risas, gritos, reacciones, momentos intensos). No conoces el contenido real del vídeo.\n\
Elige los mejores clips, hasta max_clips, priorizando score alto y picos marcados (peak_db muy por encima de baseline_db). \
Evita clips que se solapen entre sí. Puedes ajustar ligeramente start/end, pero siempre dentro del rango \
del candidato (±5 s) y respetando min_clip_sec y max_clip_sec de duración.\n\
Escribe títulos cortos (máximo 60 caracteres), atractivos y en español, sin inventar detalles concretos \
del contenido que no puedes conocer; usa títulos genéricos pero llamativos, por ejemplo \
\"Reacción explosiva al minuto 12\". El campo reason debe ser breve y explicar la métrica que justifica el clip.\n\
Responde SOLO con un objeto JSON, sin texto adicional, con este formato: \
{\"clips\":[{\"start_sec\":number,\"end_sec\":number,\"title\":string,\"reason\":string}]}";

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

    let url = format!("{}/chat/completions", base(cfg));
    let agent = agent();
    let (mut status, mut text) = post_json(&agent, &url, key, &body)?;
    if status == 400
        && text.contains("response_format")
        && let Some(obj) = body.as_object_mut()
    {
        obj.remove("response_format");
        (status, text) = post_json(&agent, &url, key, &body)?;
    }
    check_status(status, &text)?;

    let v: Value = serde_json::from_str(&text)
        .map_err(|_| AiError::BadResponse("la respuesta de la API no es JSON".into()))?;
    let content = v
        .pointer("/choices/0/message/content")
        .and_then(Value::as_str)
        .ok_or_else(|| {
            AiError::BadResponse("la respuesta no contiene choices[0].message.content".into())
        })?;
    parse_suggestions(content, video_duration_sec, cfg)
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
    out.sort_by(|a, b| a.start_sec.total_cmp(&b.start_sec));
    out.truncate(cfg.max_clips as usize);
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
        ];
        for e in errs {
            assert!(!e.to_string().contains(&c.api_key));
            assert!(!format!("{e:?}").contains(&c.api_key));
        }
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
