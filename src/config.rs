//! Carga, guardado y validación de la configuración (TOML).

use std::path::{Path, PathBuf};

use thiserror::Error;

use crate::models::{
    AiProvider, AnalysisParams, AppConfig, CONFIG_VERSION, MAX_CLIPS_LIMIT, NormRect,
    PortraitLayout,
};

#[derive(Debug, Error)]
pub enum ConfigError {
    #[error("no se pudo determinar la carpeta de configuración del usuario")]
    NoConfigDir,
    #[error("error de E/S en la configuración: {0}")]
    Io(#[from] std::io::Error),
    #[error("el archivo de configuración no es válido: {0}")]
    Parse(#[from] toml::de::Error),
    #[error("no se pudo serializar la configuración: {0}")]
    Serialize(#[from] toml::ser::Error),
}

/// Ruta del archivo de configuración (en %APPDATA% en Windows).
pub fn config_path() -> Result<PathBuf, ConfigError> {
    let dirs =
        directories::ProjectDirs::from("", "", "StreamClipper").ok_or(ConfigError::NoConfigDir)?;
    Ok(dirs.config_dir().join("config.toml"))
}

/// Carga la configuración; devuelve `AppConfig::default()` si el archivo no existe.
pub fn load() -> Result<AppConfig, ConfigError> {
    load_from(&config_path()?)
}

pub fn save(cfg: &AppConfig) -> Result<(), ConfigError> {
    save_to(&config_path()?, cfg)
}

/// IDs de modelos de Groq retirados; se migran al modelo por defecto.
const RETIRED_GROQ_MODELS: [&str; 7] = [
    "llama-3.3-70b-versatile",
    "llama-3.1-70b-versatile",
    "llama3-70b-8192",
    "llama3-8b-8192",
    "mixtral-8x7b-32768",
    "gemma2-9b-it",
    "llama-3.1-8b-instant",
];

/// Sustituye un modelo retirado de Groq por el actual. Devuelve true si cambió.
fn migrate_retired_model(cfg: &mut AppConfig) -> bool {
    if cfg.provider == AiProvider::Groq && RETIRED_GROQ_MODELS.contains(&cfg.model.trim()) {
        cfg.model = AiProvider::Groq.default_model().to_string();
        return true;
    }
    false
}

/// Migra a los defaults de la versión 2 solo los valores que siguen siendo el
/// default antiguo (no pisa lo que el usuario cambió). Devuelve true si cambió
/// la versión.
fn migrate_params(cfg: &mut AppConfig) -> bool {
    if cfg.config_version >= CONFIG_VERSION {
        return false;
    }
    let new = AnalysisParams::default();
    let a = &mut cfg.analysis;
    if a.pre_roll_sec == 8.0 {
        a.pre_roll_sec = new.pre_roll_sec;
    }
    if a.merge_gap_sec == 4.0 {
        a.merge_gap_sec = new.merge_gap_sec;
    }
    if a.max_candidates == 30 {
        a.max_candidates = new.max_candidates;
    }
    if cfg.transcribe_max == 15 {
        cfg.transcribe_max = AppConfig::default().transcribe_max;
    }
    cfg.config_version = CONFIG_VERSION;
    true
}

/// Crea el diseño de retrato a partir de la zona de webcam de versiones
/// anteriores (se asume una fuente 16:9). Devuelve true si cambió algo.
fn migrate_portrait_layout(cfg: &mut AppConfig) -> bool {
    if cfg.portrait_layout.is_some() {
        return false;
    }
    let Some(cam) = cfg.webcam_rect.and_then(NormRect::clamped) else {
        return false;
    };
    cfg.portrait_layout = Some(PortraitLayout::default_for(Some(cam), 16.0 / 9.0));
    true
}

fn load_from(path: &Path) -> Result<AppConfig, ConfigError> {
    let mut cfg = load_raw(path)?;
    let model_changed = migrate_retired_model(&mut cfg);
    let params_changed = migrate_params(&mut cfg);
    let layout_changed = migrate_portrait_layout(&mut cfg);
    if model_changed || params_changed || layout_changed {
        // Best effort: si no se puede guardar, la migración se repetirá al cargar.
        let _ = save_to(path, &cfg);
    }
    Ok(cfg)
}

fn load_raw(path: &Path) -> Result<AppConfig, ConfigError> {
    match std::fs::read_to_string(path) {
        Ok(text) => Ok(toml::from_str(&text)?),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(AppConfig::default()),
        Err(e) => Err(e.into()),
    }
}

fn save_to(path: &Path, cfg: &AppConfig) -> Result<(), ConfigError> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let text = toml::to_string_pretty(cfg)?;
    let tmp = path.with_file_name("config.toml.tmp");
    std::fs::write(&tmp, text)?;
    if let Err(e) = std::fs::rename(&tmp, path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e.into());
    }
    Ok(())
}

/// Validación para la UI: `Err(mensaje)` legible para el usuario.
pub fn validate(cfg: &AppConfig) -> Result<(), String> {
    if cfg.api_key.trim().is_empty() {
        return Err("La API key no puede estar vacía.".into());
    }
    let url = cfg.base_url.trim();
    if !(url.starts_with("http://") || url.starts_with("https://")) {
        return Err("La URL base debe empezar por http:// o https://.".into());
    }
    if cfg.model.trim().is_empty() {
        return Err("El modelo no puede estar vacío.".into());
    }
    if !(1..=MAX_CLIPS_LIMIT).contains(&cfg.max_clips) {
        return Err(format!(
            "El máximo de clips debe estar entre 1 y {MAX_CLIPS_LIMIT}."
        ));
    }
    let a = &cfg.analysis;
    if !(a.window_sec.is_finite() && a.window_sec > 0.0 && a.window_sec <= 5.0) {
        return Err("La ventana de análisis debe ser mayor que 0 y como máximo 5 s.".into());
    }
    if !(4000..=48000).contains(&a.sample_rate) {
        return Err("La frecuencia de muestreo debe estar entre 4000 y 48000 Hz.".into());
    }
    if !(a.threshold_db.is_finite() && a.threshold_db > 0.0) {
        return Err("El umbral (dB) debe ser mayor que 0.".into());
    }
    if !(a.min_clip_sec.is_finite() && a.min_clip_sec >= 3.0) {
        return Err("La duración mínima del clip debe ser de al menos 3 s.".into());
    }
    if !(a.max_clip_sec.is_finite() && a.max_clip_sec >= a.min_clip_sec) {
        return Err("La duración máxima del clip no puede ser menor que la mínima.".into());
    }
    if a.max_clip_sec > 300.0 {
        return Err("La duración máxima del clip no puede superar 300 s.".into());
    }
    if !(1..=200).contains(&a.max_candidates) {
        return Err("El máximo de candidatos debe estar entre 1 y 200.".into());
    }
    if cfg.transcribe {
        if cfg.transcription_model.trim().is_empty() {
            return Err("El modelo de transcripción no puede estar vacío.".into());
        }
        if !(1..=30).contains(&cfg.transcribe_max) {
            return Err("El máximo de tramos a transcribir debe estar entre 1 y 30.".into());
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preview_player_defaults_and_roundtrips() {
        let cfg: AppConfig = toml::from_str("max_clips = 3").unwrap();
        assert_eq!(cfg.preview_player, crate::models::PreviewPlayer::Windows);
        let cfg = AppConfig {
            preview_player: crate::models::PreviewPlayer::Ffplay,
            ..AppConfig::default()
        };
        let text = toml::to_string_pretty(&cfg).unwrap();
        let back: AppConfig = toml::from_str(&text).unwrap();
        assert_eq!(back.preview_player, crate::models::PreviewPlayer::Ffplay);
    }

    fn valid() -> AppConfig {
        AppConfig {
            api_key: "sk-secreta-123".into(),
            ..AppConfig::default()
        }
    }

    fn tmp_dir(name: &str) -> PathBuf {
        let d =
            std::env::temp_dir().join(format!("stream-clipper-{}-{}", name, std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        d
    }

    #[test]
    fn roundtrip() {
        let dir = tmp_dir("roundtrip");
        let path = dir.join("sub").join("config.toml");
        let mut cfg = valid();
        cfg.max_clips = 5;
        cfg.last_output_dir = Some(PathBuf::from("C:/salida"));
        save_to(&path, &cfg).unwrap();
        assert!(!dir.join("sub").join("config.toml.tmp").exists());
        let back = load_from(&path).unwrap();
        assert_eq!(back.api_key, cfg.api_key);
        assert_eq!(back.max_clips, 5);
        assert_eq!(back.last_output_dir, cfg.last_output_dir);
        assert_eq!(back.analysis, cfg.analysis);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn missing_file_gives_default() {
        let dir = tmp_dir("missing");
        let cfg = load_from(&dir.join("nada.toml")).unwrap();
        assert_eq!(cfg.max_clips, AppConfig::default().max_clips);
    }

    #[test]
    fn invalid_toml_is_parse_error() {
        let dir = tmp_dir("invalid");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.toml");
        std::fs::write(&path, "max_clips = [[[").unwrap();
        assert!(matches!(load_from(&path), Err(ConfigError::Parse(_))));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn partial_file_uses_defaults() {
        let dir = tmp_dir("partial");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.toml");
        std::fs::write(
            &path,
            "max_clips = 3
",
        )
        .unwrap();
        let cfg = load_from(&path).unwrap();
        assert_eq!(cfg.max_clips, 3);
        assert_eq!(cfg.model, AppConfig::default().model);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn old_config_without_new_fields_uses_defaults() {
        let dir = tmp_dir("oldcfg");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.toml");
        std::fs::write(&path, "max_clips = 4\nreencode_clips = true\n").unwrap();
        let cfg = load_from(&path).unwrap();
        assert_eq!(cfg.max_clips, 4);
        assert_eq!(cfg.output_format, crate::models::OutputFormat::Original);
        assert!(cfg.export_individual);
        assert!(cfg.make_summary);
        assert!(cfg.use_gpu_encoder);
        assert!(cfg.transcribe);
        assert_eq!(cfg.transcription_model, "whisper-large-v3-turbo");
        assert_eq!(cfg.transcription_language, "es");
        assert_eq!(cfg.transcribe_max, 30);
        assert!(cfg.transcription_keywords.contains("pentakill"));
        assert_eq!(cfg.webcam_rect, None);
        assert!(cfg.hide_webcam_in_gameplay);
        assert!(cfg.detect_lol_events);
        assert_eq!(cfg.lol_kda_rect, None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn lol_settings_roundtrip() {
        let dir = tmp_dir("lol");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.toml");
        let cfg = AppConfig {
            detect_lol_events: false,
            lol_kda_rect: Some(crate::models::NormRect::new(0.86, 0.001, 0.04, 0.026)),
            ..AppConfig::default()
        };
        save_to(&path, &cfg).unwrap();
        let back = load_from(&path).unwrap();
        assert!(!back.detect_lol_events);
        assert_eq!(back.lol_kda_rect, cfg.lol_kda_rect);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn webcam_rect_roundtrips() {
        let dir = tmp_dir("webcam");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.toml");
        let cfg = AppConfig {
            webcam_rect: Some(crate::models::NormRect::new(0.725, 0.743, 0.275, 0.257)),
            hide_webcam_in_gameplay: false,
            output_format: crate::models::OutputFormat::VerticalWebcam,
            ..AppConfig::default()
        };
        save_to(&path, &cfg).unwrap();
        let back = load_from(&path).unwrap();
        assert_eq!(back.webcam_rect, cfg.webcam_rect);
        assert!(!back.hide_webcam_in_gameplay);
        assert_eq!(
            back.output_format,
            crate::models::OutputFormat::VerticalWebcam
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn webcam_rect_migrates_to_portrait_layout() {
        let dir = tmp_dir("portrait");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.toml");
        std::fs::write(
            &path,
            "[webcam_rect]\nx = 0.728125\ny = 0.7416667\nw = 0.27031255\nh = 0.25833333\n",
        )
        .unwrap();
        let cfg = load_from(&path).unwrap();
        let cam = cfg.webcam_rect.unwrap();
        let expected = PortraitLayout::default_for(Some(cam), 16.0 / 9.0);
        assert_eq!(cfg.portrait_layout, Some(expected));
        assert!(expected.cam.is_some());
        // Se guardó, y una segunda carga no la cambia.
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("portrait_layout"));
        assert_eq!(load_from(&path).unwrap().portrait_layout, Some(expected));
        // Un diseño ya existente no se pisa.
        let custom = PortraitLayout {
            cam_fraction: 0.4,
            ..expected
        };
        let cfg = AppConfig {
            webcam_rect: Some(cam),
            portrait_layout: Some(custom),
            ..AppConfig::default()
        };
        save_to(&path, &cfg).unwrap();
        assert_eq!(load_from(&path).unwrap().portrait_layout, Some(custom));
        // Sin webcam no hay diseño.
        std::fs::write(&path, "max_clips = 3\n").unwrap();
        assert_eq!(load_from(&path).unwrap().portrait_layout, None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn retired_groq_model_is_migrated_and_saved() {
        let dir = tmp_dir("migrate");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.toml");
        std::fs::write(
            &path,
            "provider = \"Groq\"\nmodel = \"llama-3.3-70b-versatile\"\n",
        )
        .unwrap();
        let cfg = load_from(&path).unwrap();
        assert_eq!(cfg.model, "openai/gpt-oss-120b");
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("openai/gpt-oss-120b"));
        // Un modelo vigente o de otro proveedor no se toca.
        std::fs::write(
            &path,
            "provider = \"OpenAi\"\nmodel = \"llama-3.3-70b-versatile\"\n",
        )
        .unwrap();
        assert_eq!(load_from(&path).unwrap().model, "llama-3.3-70b-versatile");
        std::fs::write(&path, "model = \"qwen/qwen3.6-27b\"\n").unwrap();
        assert_eq!(load_from(&path).unwrap().model, "qwen/qwen3.6-27b");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn old_defaults_are_migrated_and_custom_values_kept() {
        let dir = tmp_dir("migparams");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.toml");
        std::fs::write(
            &path,
            "transcribe_max = 15
[analysis]
pre_roll_sec = 8.0
merge_gap_sec = 7.0
max_candidates = 30
",
        )
        .unwrap();
        let cfg = load_from(&path).unwrap();
        assert_eq!(cfg.config_version, CONFIG_VERSION);
        assert_eq!(cfg.analysis.pre_roll_sec, 5.0);
        assert_eq!(cfg.analysis.merge_gap_sec, 7.0);
        assert_eq!(cfg.analysis.max_candidates, 40);
        assert_eq!(cfg.transcribe_max, 30);
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("config_version = 2"));
        // Ya migrada: un valor puesto a mano igual al antiguo no se vuelve a tocar.
        std::fs::write(
            &path,
            "config_version = 2
transcribe_max = 15
[analysis]
pre_roll_sec = 8.0
",
        )
        .unwrap();
        let cfg = load_from(&path).unwrap();
        assert_eq!(cfg.transcribe_max, 15);
        assert_eq!(cfg.analysis.pre_roll_sec, 8.0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn debug_hides_key() {
        let cfg = valid();
        assert!(!format!("{cfg:?}").contains("sk-secreta-123"));
    }

    #[test]
    fn validate_ok_and_errors() {
        assert!(validate(&valid()).is_ok());
        let mut c = valid();
        c.api_key = "   ".into();
        assert!(validate(&c).is_err());
        let mut c = valid();
        c.base_url = "ftp://x".into();
        assert!(validate(&c).is_err());
        let mut c = valid();
        c.model = " ".into();
        assert!(validate(&c).is_err());
        let mut c = valid();
        c.max_clips = 0;
        assert!(validate(&c).is_err());
        c.max_clips = 41;
        assert!(validate(&c).is_err());
        c.max_clips = 40;
        assert!(validate(&c).is_ok());
        c.max_clips = 1;
        assert!(validate(&c).is_ok());
        let mut c = valid();
        c.analysis.window_sec = 0.0;
        assert!(validate(&c).is_err());
        c.analysis.window_sec = 6.0;
        assert!(validate(&c).is_err());
        let mut c = valid();
        c.analysis.sample_rate = 100;
        assert!(validate(&c).is_err());
        let mut c = valid();
        c.analysis.threshold_db = 0.0;
        assert!(validate(&c).is_err());
        let mut c = valid();
        c.analysis.min_clip_sec = 2.0;
        assert!(validate(&c).is_err());
        let mut c = valid();
        c.analysis.min_clip_sec = 70.0;
        assert!(validate(&c).is_err());
        let mut c = valid();
        c.analysis.max_clip_sec = 301.0;
        assert!(validate(&c).is_err());
        let mut c = valid();
        c.analysis.max_candidates = 0;
        assert!(validate(&c).is_err());
        c.analysis.max_candidates = 201;
        assert!(validate(&c).is_err());
        let mut c = valid();
        c.transcription_model = " ".into();
        assert!(validate(&c).is_err());
        c.transcribe = false;
        assert!(validate(&c).is_ok());
        let mut c = valid();
        c.transcribe_max = 0;
        assert!(validate(&c).is_err());
        c.transcribe_max = 31;
        assert!(validate(&c).is_err());
    }
}
