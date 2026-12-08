//! Caché del análisis por video: evita repetir ffmpeg, OCR, Whisper y la IA.
//!
//! Se guarda un JSON por video en `<datos de la app>/cache`. La clave es la ruta
//! canónica + tamaño + fecha de modificación. Nunca se guarda la API key.
//! La caché es "best effort": cualquier fallo se ignora y se analiza de cero.

use std::collections::hash_map::DefaultHasher;
use std::fs;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::models::{AppConfig, CandidateSegment, ClipSuggestion};

/// Versión del formato; si cambia, las entradas antiguas se ignoran.
pub const CACHE_VERSION: u32 = 1;
/// Máximo de archivos de caché conservados.
pub const MAX_ENTRIES: usize = 50;

#[derive(Debug, Error)]
pub enum CacheError {
    #[error("no se pudo determinar la carpeta de datos del usuario")]
    NoDataDir,
    #[error("error de E/S en la caché: {0}")]
    Io(#[from] std::io::Error),
    #[error("formato de caché no válido: {0}")]
    Json(#[from] serde_json::Error),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CacheEntry {
    pub version: u32,
    pub path: PathBuf,
    pub size: u64,
    pub mtime_ms: u64,
    /// Segundos unix del guardado.
    pub saved_at: u64,
    pub duration_sec: f64,
    #[serde(default)]
    pub candidates: Vec<CandidateSegment>,
    #[serde(default)]
    pub suggestions: Vec<ClipSuggestion>,
    /// Parámetros que cambian los candidatos.
    pub detection_fp: String,
    /// Parámetros que cambian la respuesta de la IA.
    pub ai_fp: String,
}

/// Datos que aporta el pipeline para guardar.
pub struct SaveData<'a> {
    pub duration_sec: f64,
    pub candidates: &'a [CandidateSegment],
    pub suggestions: &'a [ClipSuggestion],
    pub config: &'a AppConfig,
}

/// Huella de detección (candidatos). Usa el máximo de candidatos efectivo.
pub fn detection_fingerprint(cfg: &AppConfig) -> String {
    let mut analysis = cfg.analysis.clone();
    analysis.max_candidates = analysis.max_candidates.max(cfg.max_clips as usize);
    let (model, lang, max, kw) = if cfg.transcribe {
        (
            cfg.transcription_model.trim(),
            cfg.transcription_language.trim(),
            cfg.transcribe_max,
            cfg.transcription_keywords.trim(),
        )
    } else {
        ("", "", 0, "")
    };
    format!(
        "{analysis:?}|lol={}|kda={:?}|cam={:?}|tr={}|{model}|{lang}|{max}|{kw}",
        cfg.detect_lol_events, cfg.lol_kda_rect, cfg.webcam_rect, cfg.transcribe
    )
}

/// Huella de IA (sin la API key).
pub fn ai_fingerprint(cfg: &AppConfig) -> String {
    format!(
        "{:?}|{}|{}|{}",
        cfg.provider,
        cfg.base_url.trim(),
        cfg.model.trim(),
        cfg.max_clips
    )
}

fn mtime_ms(meta: &fs::Metadata) -> Option<u64> {
    let d = meta.modified().ok()?.duration_since(UNIX_EPOCH).ok()?;
    u64::try_from(d.as_millis()).ok()
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Clave del video: (ruta canónica, tamaño, mtime en ms).
fn video_key(input: &Path) -> Option<(PathBuf, u64, u64)> {
    let canon = fs::canonicalize(input).ok()?;
    let meta = fs::metadata(&canon).ok()?;
    Some((canon, meta.len(), mtime_ms(&meta)?))
}

fn file_name_for(key: &(PathBuf, u64, u64)) -> String {
    let mut h = DefaultHasher::new();
    key.hash(&mut h);
    format!("{:016x}.json", h.finish())
}

/// Carpeta de caché con las operaciones de lectura, escritura y poda.
pub struct Store {
    dir: PathBuf,
}

impl Store {
    pub fn new(dir: PathBuf) -> Self {
        Self { dir }
    }

    pub fn default_store() -> Result<Self, CacheError> {
        let dirs =
            directories::ProjectDirs::from("", "", "StreamClipper").ok_or(CacheError::NoDataDir)?;
        Ok(Self::new(dirs.data_dir().join("cache")))
    }

    /// Entrada válida del video (misma ruta, tamaño y fecha), si existe.
    pub fn load(&self, input: &Path) -> Option<CacheEntry> {
        let key = video_key(input)?;
        let text = fs::read_to_string(self.dir.join(file_name_for(&key))).ok()?;
        let entry: CacheEntry = serde_json::from_str(&text).ok()?;
        (entry.version == CACHE_VERSION
            && entry.path == key.0
            && entry.size == key.1
            && entry.mtime_ms == key.2)
            .then_some(entry)
    }

    pub fn save(&self, input: &Path, data: &SaveData) -> Result<(), CacheError> {
        let Some(key) = video_key(input) else {
            return Ok(());
        };
        let entry = CacheEntry {
            version: CACHE_VERSION,
            path: key.0.clone(),
            size: key.1,
            mtime_ms: key.2,
            saved_at: now_secs(),
            duration_sec: data.duration_sec,
            candidates: data.candidates.to_vec(),
            suggestions: data.suggestions.to_vec(),
            detection_fp: detection_fingerprint(data.config),
            ai_fp: ai_fingerprint(data.config),
        };
        fs::create_dir_all(&self.dir)?;
        let name = file_name_for(&key);
        let path = self.dir.join(&name);
        let tmp = self.dir.join(format!("{name}.tmp"));
        fs::write(&tmp, serde_json::to_vec(&entry)?)?;
        if let Err(e) = fs::rename(&tmp, &path) {
            let _ = fs::remove_file(&tmp);
            return Err(e.into());
        }
        self.prune(MAX_ENTRIES);
        Ok(())
    }

    /// Borra los archivos más antiguos hasta dejar `max`.
    fn prune(&self, max: usize) {
        let Ok(rd) = fs::read_dir(&self.dir) else {
            return;
        };
        let mut files: Vec<(SystemTime, PathBuf)> = rd
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.extension().is_some_and(|x| x == "json"))
            .map(|p| {
                let t = fs::metadata(&p)
                    .and_then(|m| m.modified())
                    .unwrap_or(UNIX_EPOCH);
                (t, p)
            })
            .collect();
        if files.len() <= max {
            return;
        }
        files.sort();
        let excess = files.len() - max;
        for (_, p) in files.into_iter().take(excess) {
            let _ = fs::remove_file(p);
        }
    }

    /// Borra todo; devuelve cuántos archivos se eliminaron.
    pub fn clear(&self) -> usize {
        let Ok(rd) = fs::read_dir(&self.dir) else {
            return 0;
        };
        rd.flatten()
            .filter(|e| {
                e.path()
                    .extension()
                    .is_some_and(|x| x == "json" || x == "tmp")
            })
            .filter(|e| fs::remove_file(e.path()).is_ok())
            .count()
    }
}

/// Entrada guardada del video en la caché por defecto.
pub fn lookup(input: &Path) -> Option<CacheEntry> {
    Store::default_store().ok()?.load(input)
}

/// Guarda en la caché por defecto; devuelve el error para que el llamador lo registre.
pub fn save(input: &Path, data: &SaveData) -> Result<(), CacheError> {
    Store::default_store()?.save(input, data)
}

/// Borra todos los análisis guardados.
pub fn clear_all() -> usize {
    Store::default_store().map(|s| s.clear()).unwrap_or(0)
}

/// "AAAA-MM-DD HH:MM UTC" a partir de segundos unix.
pub fn format_date(secs: u64) -> String {
    let days = (secs / 86400) as i64;
    let rem = secs % 86400;
    // Fecha civil desde días desde 1970-01-01 (algoritmo de H. Hinnant).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!(
        "{y:04}-{m:02}-{d:02} {:02}:{:02} UTC",
        rem / 3600,
        rem % 3600 / 60
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::File;
    use std::time::Duration;

    fn tmp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("sc-cache-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    fn video(dir: &Path, name: &str, content: &str) -> PathBuf {
        let p = dir.join(name);
        fs::write(&p, content).unwrap();
        p
    }

    fn cand() -> CandidateSegment {
        CandidateSegment {
            id: 1,
            start_sec: 10.0,
            end_sec: 40.0,
            duration_sec: 30.0,
            peak_db: -3.0,
            mean_db: -10.0,
            baseline_db: -30.0,
            score: 5.0,
            transcript: Some("hola".into()),
            event: Some("Triple kill (7/2/3)".into()),
        }
    }

    fn sugg() -> ClipSuggestion {
        ClipSuggestion {
            start_sec: 10.0,
            end_sec: 40.0,
            title: "t".into(),
            reason: "r".into(),
        }
    }

    #[test]
    fn roundtrip_and_no_api_key() {
        let dir = tmp("rt");
        let store = Store::new(dir.join("cache"));
        let v = video(&dir, "a.mp4", "datos");
        let cfg = AppConfig {
            api_key: "sk-secreta-999".into(),
            ..AppConfig::default()
        };
        let (c, s) = ([cand()], [sugg()]);
        let data = SaveData {
            duration_sec: 123.0,
            candidates: &c,
            suggestions: &s,
            config: &cfg,
        };
        store.save(&v, &data).unwrap();
        let e = store.load(&v).unwrap();
        assert_eq!(e.duration_sec, 123.0);
        assert_eq!(e.candidates[0].transcript.as_deref(), Some("hola"));
        assert_eq!(
            e.candidates[0].event.as_deref(),
            Some("Triple kill (7/2/3)")
        );
        assert_eq!(e.suggestions[0].title, "t");
        assert_eq!(e.detection_fp, detection_fingerprint(&cfg));
        assert_eq!(e.ai_fp, ai_fingerprint(&cfg));
        for f in fs::read_dir(dir.join("cache")).unwrap().flatten() {
            let text = fs::read_to_string(f.path()).unwrap();
            assert!(!text.contains("sk-secreta-999"));
            assert!(f.path().extension().is_some_and(|x| x == "json"));
        }
        // Si el video cambia (tamaño), la entrada deja de valer.
        fs::write(&v, "datos distintos mas largos").unwrap();
        assert!(store.load(&v).is_none());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn fingerprints_differ() {
        let base = AppConfig::default();
        let d0 = detection_fingerprint(&base);
        let a0 = ai_fingerprint(&base);

        let mut c = base.clone();
        c.analysis.threshold_db += 1.0;
        assert_ne!(detection_fingerprint(&c), d0);
        let mut c = base.clone();
        c.detect_lol_events = !c.detect_lol_events;
        assert_ne!(detection_fingerprint(&c), d0);
        let mut c = base.clone();
        c.transcribe = false;
        assert_ne!(detection_fingerprint(&c), d0);
        // Solo cambia la IA: la detección se mantiene.
        let mut c = base.clone();
        c.model = "otro-modelo".into();
        c.api_key = "x".into();
        assert_eq!(detection_fingerprint(&c), d0);
        assert_ne!(ai_fingerprint(&c), a0);
        // La API key no influye.
        let mut c = base.clone();
        c.api_key = "otra".into();
        assert_eq!(ai_fingerprint(&c), a0);
    }

    #[test]
    fn prunes_to_limit_keeping_newest() {
        let dir = tmp("prune");
        let store = Store::new(dir.join("cache"));
        fs::create_dir_all(&store.dir).unwrap();
        for i in 0..(MAX_ENTRIES + 5) {
            let p = store.dir.join(format!("{i:03}.json"));
            let f = File::create(&p).unwrap();
            f.set_modified(UNIX_EPOCH + Duration::from_secs(1_000_000 + i as u64))
                .unwrap();
        }
        store.prune(MAX_ENTRIES);
        let n = fs::read_dir(&store.dir).unwrap().count();
        assert_eq!(n, MAX_ENTRIES);
        assert!(!store.dir.join("000.json").exists());
        assert!(
            store
                .dir
                .join(format!("{:03}.json", MAX_ENTRIES + 4))
                .exists()
        );
        assert_eq!(store.clear(), MAX_ENTRIES);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn corrupt_file_is_ignored() {
        let dir = tmp("corrupt");
        let store = Store::new(dir.join("cache"));
        let v = video(&dir, "a.mp4", "datos");
        let cfg = AppConfig::default();
        let data = SaveData {
            duration_sec: 1.0,
            candidates: &[],
            suggestions: &[],
            config: &cfg,
        };
        store.save(&v, &data).unwrap();
        let key = video_key(&v).unwrap();
        fs::write(store.dir.join(file_name_for(&key)), "{ esto no es json").unwrap();
        assert!(store.load(&v).is_none());
        // Y se puede volver a guardar encima.
        store.save(&v, &data).unwrap();
        assert!(store.load(&v).is_some());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn formats_dates() {
        assert_eq!(format_date(0), "1970-01-01 00:00 UTC");
        assert_eq!(format_date(1_700_000_000), "2023-11-14 22:13 UTC");
    }
}
