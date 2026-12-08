//! Recorte de clips con ffmpeg.

use std::path::{Path, PathBuf};
use std::process::Stdio;

use super::encode::{Render, render, run_child};
use super::{Ctx, FfmpegPaths, MediaError, hidden_command};
use crate::models::{
    ClipSuggestion, ExportOptions, ExportedClip, NormRect, OutputFormat, PortraitLayout,
};

/// Elige una ruta de salida que no exista todavía (`_2`, `_3`, ...).
pub(crate) fn unique_path(dir: &Path, stem: &str, ext: &str) -> PathBuf {
    let first = dir.join(format!("{stem}.{ext}"));
    if !first.exists() {
        return first;
    }
    let mut n = 2u32;
    loop {
        let p = dir.join(format!("{stem}_{n}.{ext}"));
        if !p.exists() || n == u32::MAX {
            return p;
        }
        n += 1;
    }
}

/// Ancho y alto de la salida vertical (9:16).
const VERT_W: u32 = 1080;
const VERT_H: u32 = 1920;

/// Datos del formato `VerticalWebcam` que necesita el grafo de filtros.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct VerticalOpts {
    pub webcam: Option<NormRect>,
    pub hide_webcam: bool,
    /// Diseño dividido para `VerticalWebcam` (ya normalizado). `None`: se
    /// deriva de `webcam` suponiendo una fuente 16:9.
    pub layout: Option<PortraitLayout>,
}

impl VerticalOpts {
    /// Rectángulo de webcam válido (recortado al fotograma), si lo hay.
    pub fn valid_webcam(&self) -> Option<NormRect> {
        self.webcam.and_then(NormRect::clamped)
    }
}

/// Alto del juego completo (16:9 a 1080 de ancho, par).
const GAME_H: u32 = 608;
/// Margen entre la webcam y el juego.
const CAM_GAP: u32 = 20;
/// Alto máximo de la webcam: ~45 % del lienzo.
const CAM_MAX_H: u32 = 864;

/// Expresiones de `crop` (píxeles pares a partir de `iw`/`ih`) para un rectángulo normalizado.
fn crop_expr(r: NormRect) -> String {
    format!(
        "crop=w=trunc(iw*{:.5}/2)*2:h=trunc(ih*{:.5}/2)*2:x=trunc(iw*{:.5}/2)*2:y=trunc(ih*{:.5}/2)*2",
        r.w, r.h, r.x, r.y
    )
}

/// Grafo de `VerticalWebcam`: pantalla dividida con el `PortraitLayout`. La
/// webcam y el juego se recortan de la fuente (cada uno con su rectángulo) y
/// se escalan a su franja de 1080 px de ancho; `vstack` las une sin
/// superponerlas (webcam arriba o abajo según `cam_on_top`). Sin webcam, solo
/// el recorte del juego a 1080x1920. La salida lleva `setsar=1`.
fn portrait_graph(layout: PortraitLayout, input: &str, p: &str, output: &str) -> String {
    let w = PortraitLayout::CANVAS_W;
    let (cam_h, game_h) = layout.slot_sizes();
    let game = crop_expr(layout.game);
    let Some(cam) = layout.cam else {
        return format!("[{input}]{game},scale={w}:{game_h}:flags=bicubic,setsar=1[{output}]");
    };
    let cam = crop_expr(cam);
    let order = if layout.cam_on_top {
        format!("[{p}c][{p}g]")
    } else {
        format!("[{p}g][{p}c]")
    };
    [
        format!("[{input}]split=2[{p}a][{p}b]"),
        format!("[{p}a]{game},scale={w}:{game_h}:flags=bicubic,setsar=1[{p}g]"),
        format!("[{p}b]{cam},scale={w}:{cam_h}:flags=bicubic,setsar=1[{p}c]"),
        format!("{order}vstack=inputs=2[{output}]"),
    ]
    .join(";")
}

/// Grafo de `VerticalWebcamFull`: fondo desenfocado y oscurecido; arriba la webcam
/// (ancho 1080, o alto máximo `CAM_MAX_H` si es muy alta); debajo el juego
/// completo a 1080x608 justo debajo, con un margen de `CAM_GAP` px; el bloque
/// queda centrado verticalmente en el lienzo.
///
/// Webcam y juego forman una columna (`vstack`) con transparencia; el hueco
/// entre ambos se logra con `pad` sobre la webcam (alto propio + margen), sin
/// necesidad de conocer la resolución de entrada.
fn webcam_graph(rect: NormRect, hide: bool, input: &str, p: &str, output: &str) -> String {
    let (w, h) = (VERT_W, VERT_H);
    let (sw, sh) = (w / 4, h / 4);
    let (rx, ry, rw, rh) = (rect.x, rect.y, rect.w, rect.h);
    // Recorte en píxeles pares a partir de las dimensiones del propio stream.
    let crop = format!(
        "crop=w=trunc(iw*{rw:.5}/2)*2:h=trunc(ih*{rh:.5}/2)*2:\
         x=trunc(iw*{rx:.5}/2)*2:y=trunc(ih*{ry:.5}/2)*2"
    );
    let game_src = if hide {
        format!(
            "[{p}c]scale={w}:{GAME_H}:force_original_aspect_ratio=decrease:force_divisible_by=2,\
             split=2[{p}ga][{p}gb];\
             [{p}gb]{crop},boxblur=lr=min(w\\,h)/5:lp=2[{p}gp];\
             [{p}ga][{p}gp]overlay=x=trunc(W*{rx:.5}/2)*2:y=trunc(H*{ry:.5}/2)*2[{p}gs]"
        )
    } else {
        format!(
            "[{p}c]scale={w}:{GAME_H}:force_original_aspect_ratio=decrease:force_divisible_by=2\
             [{p}gs]"
        )
    };
    format!(
        "[{input}]split=3[{p}a][{p}b][{p}c];\
         [{p}a]scale={sw}:{sh}:force_original_aspect_ratio=increase:flags=fast_bilinear,\
         crop={sw}:{sh},boxblur=10:2,eq=brightness=-0.15,scale={w}:{h}:flags=fast_bilinear[{p}bg];\
         [{p}b]{crop},scale={w}:{CAM_MAX_H}:force_original_aspect_ratio=decrease:force_divisible_by=2,\
         format=yuva420p,pad={w}:ih+{CAM_GAP}:(ow-iw)/2:0:color=black@0[{p}cam];\
         {game_src};\
         [{p}gs]format=yuva420p,pad={w}:{GAME_H}:(ow-iw)/2:(oh-ih)/2:color=black@0[{p}game];\
         [{p}cam][{p}game]vstack=inputs=2[{p}col];\
         [{p}bg][{p}col]overlay=0:(H-h)/2,setsar=1[{output}]"
    )
}

/// Fragmento de `-filter_complex` que convierte `[input]` a 1080x1920 (SAR 1)
/// y lo deja en `[output]`. `prefix` hace únicas las etiquetas internas, de
/// modo que se puede usar varias veces en un mismo grafo. Devuelve `None`
/// para `OutputFormat::Original`.
///
/// - `VerticalCrop`: recorte central 9:16 válido para cualquier aspecto
///   (ancho = min(iw, ih*9/16), alto = min(ih, iw*16/9), pares).
/// - `VerticalBlur`: fondo = frame cubriendo 1080x1920, reducido a 1/4 con
///   `fast_bilinear`, `boxblur` y vuelto a escalar (barato); delante el frame
///   a ancho 1080 centrado con `overlay`. Un único `setsar=1` al final.
/// - `VerticalWebcam`: ver `portrait_graph` (sin diseño ni webcam, el juego
///   centrado a pantalla completa).
/// - `VerticalWebcamFull`: ver `webcam_graph`; sin webcam válida degrada a
///   `VerticalBlur`.
pub(crate) fn vertical_graph(
    format: OutputFormat,
    opts: VerticalOpts,
    input: &str,
    prefix: &str,
    output: &str,
) -> Option<String> {
    let (w, h) = (VERT_W, VERT_H);
    match format {
        OutputFormat::Original => None,
        OutputFormat::VerticalCrop => Some(format!(
            "[{input}]crop=trunc(min(iw\\,ih*9/16)/2)*2:trunc(min(ih\\,iw*16/9)/2)*2,\
                 scale={w}:{h},setsar=1[{output}]"
        )),
        OutputFormat::VerticalWebcam => {
            let layout = opts
                .layout
                .unwrap_or_else(|| PortraitLayout::default_for(opts.valid_webcam(), 16.0 / 9.0));
            Some(portrait_graph(layout, input, prefix, output))
        }
        OutputFormat::VerticalWebcamFull => match opts.valid_webcam() {
            Some(rect) => Some(webcam_graph(rect, opts.hide_webcam, input, prefix, output)),
            None => vertical_graph(OutputFormat::VerticalBlur, opts, input, prefix, output),
        },
        OutputFormat::VerticalBlur => {
            let (sw, sh) = (w / 4, h / 4);
            Some(format!(
                "[{input}]split=2[{prefix}a][{prefix}b];\
                 [{prefix}a]scale={sw}:{sh}:force_original_aspect_ratio=increase:flags=fast_bilinear,\
                 crop={sw}:{sh},boxblur=10:2,scale={w}:{h}:flags=fast_bilinear[{prefix}bg];\
                 [{prefix}b]scale={w}:-2[{prefix}fg];\
                 [{prefix}bg][{prefix}fg]overlay=(W-w)/2:(H-h)/2,setsar=1[{output}]"
            ))
        }
    }
}

/// Pregunta a ffprobe qué tipos de stream tiene el archivo: `(video, audio)`.
pub(crate) fn probe_streams(paths: &FfmpegPaths, input: &Path) -> Result<(bool, bool), MediaError> {
    let out = hidden_command(&paths.ffprobe)
        .args([
            "-hide_banner",
            "-v",
            "error",
            "-show_entries",
            "stream=codec_type",
            "-of",
            "csv=p=0",
        ])
        .arg(input)
        .stdin(Stdio::null())
        .output()
        .map_err(|source| MediaError::Spawn {
            tool: "ffprobe",
            source,
        })?;
    if !out.status.success() {
        return Err(MediaError::ProcessFailed {
            tool: "ffprobe",
            code: out.status.code(),
            stderr: String::from_utf8_lossy(&out.stderr).trim().to_string(),
        });
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let has = |kind: &str| text.lines().any(|l| l.trim() == kind);
    Ok((has("video"), has("audio")))
}

/// Exporta un clip. Si `opts.needs_reencode()` se recodifica con los mismos
/// parámetros que los tramos del resumen (para poder unirlos sin recodificar).
pub fn export_clip(
    paths: &FfmpegPaths,
    input: &Path,
    output_dir: &Path,
    index: usize,
    suggestion: &ClipSuggestion,
    opts: &ExportOptions,
    ctx: &mut Ctx,
) -> Result<ExportedClip, MediaError> {
    if !suggestion.start_sec.is_finite() || !suggestion.end_sec.is_finite() {
        return Err(MediaError::InvalidMedia(
            "Los tiempos del clip no son válidos.".into(),
        ));
    }
    let start = suggestion.start_sec.max(0.0);
    let end = suggestion.end_sec;
    if end <= start {
        return Err(MediaError::InvalidMedia(
            "El clip debe terminar después de su inicio.".into(),
        ));
    }
    let duration = end - start;
    let reencode = opts.needs_reencode();

    let has_audio = if reencode {
        let (has_video, has_audio) = probe_streams(paths, input)?;
        if !has_video {
            return Err(MediaError::InvalidMedia(
                "El archivo no tiene video; no se puede recodificar.".into(),
            ));
        }
        has_audio
    } else {
        false
    };

    std::fs::create_dir_all(output_dir)?;
    let ext = if reencode {
        "mp4".to_string()
    } else {
        input
            .extension()
            .and_then(|e| e.to_str())
            .filter(|e| !e.is_empty())
            .map(str::to_lowercase)
            .unwrap_or_else(|| "mp4".to_string())
    };
    let stem = format!("{index:02}_{}", sanitize_filename(&suggestion.title));
    let out = unique_path(output_dir, &stem, &ext);

    if reencode {
        let label = format!("Clip {index}");
        let job = Render {
            input,
            start,
            duration,
            format: opts.format,
            vertical: opts.vertical(),
            has_audio,
            use_gpu: opts.use_gpu,
            out: &out,
            label: &label,
        };
        render(paths, &job, ctx.cancel, &mut *ctx.log, &mut |_| {})?;
    } else {
        let mut cmd = hidden_command(&paths.ffmpeg);
        cmd.args(["-hide_banner", "-nostdin", "-v", "error"])
            .arg("-ss")
            .arg(format!("{start:.3}"))
            .arg("-i")
            .arg(input)
            .arg("-t")
            .arg(format!("{duration:.3}"))
            .args(["-map", "0:v:0?", "-map", "0:a:0?"])
            .args(["-c", "copy", "-avoid_negative_ts", "make_zero"])
            .arg("-y")
            .arg(&out);
        run_child(cmd, ctx.cancel, &out, None)?;
    }

    Ok(ExportedClip {
        index,
        suggestion: suggestion.clone(),
        path: out,
        duration_sec: end - start,
    })
}

fn is_reserved(name: &str) -> bool {
    let up = name.to_uppercase();
    matches!(up.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || ((up.starts_with("COM") || up.starts_with("LPT"))
            && up.len() == 4
            && matches!(up.as_bytes()[3], b'1'..=b'9'))
}

/// Convierte un título en un nombre de archivo válido en Windows.
pub fn sanitize_filename(title: &str) -> String {
    let mut s = String::with_capacity(title.len());
    for c in title.chars() {
        if c.is_control() || matches!(c, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*') {
            continue;
        }
        let c = if c.is_whitespace() { '_' } else { c };
        if c == '_' && s.ends_with('_') {
            continue;
        }
        s.push(c);
    }
    let trim = |x: &str| {
        x.trim_matches(|c: char| c == '.' || c == '_' || c == ' ')
            .to_string()
    };
    let mut s = trim(&s);
    if s.chars().count() > 60 {
        s = trim(&s.chars().take(60).collect::<String>());
    }
    if s.is_empty() {
        return "clip".to_string();
    }
    // Windows también trata "CON.txt" como reservado: se mira la parte previa al punto.
    let base = s.split('.').next().unwrap_or("");
    if is_reserved(base) {
        s = format!("clip_{s}");
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::OutputFormat;
    use std::sync::atomic::AtomicBool;

    fn ctx(cancel: &AtomicBool) -> Ctx<'_> {
        Ctx {
            cancel,
            progress: Box::leak(Box::new(|_: f32| {})),
            log: Box::leak(Box::new(|_: String| {})),
        }
    }

    fn opts(reencode: bool) -> ExportOptions {
        ExportOptions {
            reencode,
            format: OutputFormat::Original,
            use_gpu: true,
            webcam: None,
            hide_webcam: true,
            layout: None,
        }
    }

    #[test]
    fn sanitize_basic() {
        assert_eq!(sanitize_filename("Hola  mundo"), "Hola_mundo");
        assert_eq!(sanitize_filename("a<b>c:d\"e/f\\g|h?i*j"), "abcdefghij");
        assert_eq!(
            sanitize_filename("  ..Título   épico ñandú.. "),
            "Título_épico_ñandú"
        );
        assert_eq!(sanitize_filename("a\u{0}b\tc\nd"), "abcd");
        assert_eq!(sanitize_filename("a___b"), "a_b");
    }

    #[test]
    fn sanitize_empty_and_reserved() {
        assert_eq!(sanitize_filename(""), "clip");
        assert_eq!(sanitize_filename("???"), "clip");
        assert_eq!(sanitize_filename("con"), "clip_con");
        assert_eq!(sanitize_filename("NUL"), "clip_NUL");
        assert_eq!(sanitize_filename("Com1"), "clip_Com1");
        assert_eq!(sanitize_filename("lpt9"), "clip_lpt9");
        assert_eq!(sanitize_filename("COM0"), "COM0");
        assert_eq!(sanitize_filename("console"), "console");
    }

    #[test]
    fn sanitize_length_limit() {
        let long = "ñ".repeat(100);
        assert_eq!(sanitize_filename(&long).chars().count(), 60);
        let s = format!("{}  {}", "a".repeat(59), "b".repeat(10));
        let out = sanitize_filename(&s);
        assert!(out.chars().count() <= 60);
        assert!(!out.ends_with('_'));
    }

    fn make_source(paths: &FfmpegPaths, name: &str) -> Option<PathBuf> {
        let file = std::env::temp_dir().join(format!("{name}_{}.mp4", std::process::id()));
        let st = hidden_command(&paths.ffmpeg)
            .args(["-hide_banner", "-nostdin", "-v", "error", "-y"])
            .args([
                "-f",
                "lavfi",
                "-i",
                "testsrc=size=160x120:rate=10:duration=6",
            ])
            .args(["-f", "lavfi", "-i", "sine=frequency=440:duration=6"])
            .args([
                "-c:v",
                "libx264",
                "-preset",
                "ultrafast",
                "-c:a",
                "aac",
                "-shortest",
            ])
            .arg(&file)
            .status()
            .ok()?;
        st.success().then_some(file)
    }

    #[test]
    fn integration_export() {
        let Ok(paths) = crate::media::ffmpeg::resolve(None) else {
            return;
        };
        let Some(src) = make_source(&paths, "sc_export_src") else {
            return;
        };
        let out_dir = std::env::temp_dir().join(format!("sc_export_out_{}", std::process::id()));
        let sug = ClipSuggestion {
            start_sec: 1.0,
            end_sec: 3.0,
            title: "Prueba: clip?".into(),
            reason: String::new(),
        };
        let cancel = AtomicBool::new(false);
        for reencode in [false, true] {
            let r = export_clip(
                &paths,
                &src,
                &out_dir,
                1,
                &sug,
                &opts(reencode),
                &mut ctx(&cancel),
            );
            let Ok(r) = r else {
                panic!("export failed (reencode={reencode})");
            };
            let len = std::fs::metadata(&r.path).map(|m| m.len()).unwrap_or(0);
            assert!(len > 0);
            assert_eq!(r.duration_sec, 2.0);
        }
        let names: Vec<String> = std::fs::read_dir(&out_dir)
            .map(|d| {
                d.flatten()
                    .map(|e| e.file_name().to_string_lossy().into())
                    .collect()
            })
            .unwrap_or_default();
        assert!(
            names.contains(&"01_Prueba_clip.mp4".to_string()),
            "{names:?}"
        );
        assert!(
            names.contains(&"01_Prueba_clip_2.mp4".to_string()),
            "{names:?}"
        );

        let cancel = AtomicBool::new(true);
        let r = export_clip(
            &paths,
            &src,
            &out_dir,
            2,
            &sug,
            &opts(true),
            &mut ctx(&cancel),
        );
        assert!(matches!(r, Err(MediaError::Cancelled)));

        let _ = std::fs::remove_file(&src);
        let _ = std::fs::remove_dir_all(&out_dir);
    }

    #[test]
    fn video_filter_shapes() {
        let vf = |f| vertical_graph(f, VerticalOpts::default(), "0:v", "v", "vout");
        assert!(vf(OutputFormat::Original).is_none());
        let c = vf(OutputFormat::VerticalCrop).unwrap_or_default();
        assert!(c.starts_with(
            "[0:v]crop=trunc(min(iw\\,ih*9/16)/2)*2:trunc(min(ih\\,iw*16/9)/2)*2,scale=1080:1920,setsar=1"
        ));
        assert!(c.ends_with("[vout]"));
        let b = vf(OutputFormat::VerticalBlur).unwrap_or_default();
        assert!(b.starts_with("[0:v]split=2"));
        assert!(b.contains("boxblur"));
        assert!(b.contains("flags=fast_bilinear"));
        assert_eq!(b.matches("setsar").count(), 1);
        assert!(b.contains("overlay=(W-w)/2:(H-h)/2"));
        assert!(b.ends_with("[vout]"));
        assert!(!b.contains(' '));
        let p = vertical_graph(
            OutputFormat::VerticalBlur,
            VerticalOpts::default(),
            "3:v",
            "c3",
            "x3",
        )
        .unwrap_or_default();
        assert!(p.starts_with("[3:v]split=2[c3a][c3b]"));
        assert!(p.ends_with("[x3]"));
    }

    fn webcam_opts(rect: Option<NormRect>, hide: bool) -> VerticalOpts {
        VerticalOpts {
            webcam: rect,
            hide_webcam: hide,
            layout: None,
        }
    }

    #[test]
    fn webcam_graph_shapes() {
        let rect = NormRect::new(0.725, 0.743, 0.275, 0.257);
        let g = |r, hide| {
            vertical_graph(
                OutputFormat::VerticalWebcamFull,
                webcam_opts(r, hide),
                "0:v",
                "v",
                "vout",
            )
            .unwrap_or_default()
        };
        let a = g(Some(rect), true);
        assert!(a.starts_with("[0:v]split=3[va][vb][vc]"));
        assert!(a.contains("crop=w=trunc(iw*0.27500/2)*2:h=trunc(ih*0.25700/2)*2"));
        assert!(a.contains("x=trunc(iw*0.72500/2)*2:y=trunc(ih*0.74300/2)*2"));
        assert!(a.contains("eq=brightness=-0.15"));
        assert!(a.contains("flags=fast_bilinear"));
        assert!(a.contains("scale=1080:864:force_original_aspect_ratio=decrease"));
        assert!(a.contains("scale=1080:608:force_original_aspect_ratio=decrease"));
        assert!(a.contains("vstack=inputs=2"));
        assert!(a.contains(r"boxblur=lr=min(w\,h)/5"));
        assert!(a.contains("overlay=x=trunc(W*0.72500/2)*2:y=trunc(H*0.74300/2)*2"));
        assert_eq!(a.matches("setsar").count(), 1);
        assert!(a.ends_with("[vout]"));
        assert!(!a.contains(' '));
        // Sin ocultar la webcam en el juego no hay parche.
        let b = g(Some(rect), false);
        assert!(!b.contains("boxblur=lr"));
        assert!(b.contains("split=3"));
        assert!(!b.contains("[vga]"));
        // Rect casi vertical y rect enorme: siguen dando un grafo válido.
        for r in [
            NormRect::new(0.9, 0.0, 0.1, 0.9),
            NormRect::new(-0.5, -0.5, 3.0, 3.0),
            NormRect::new(0.0, 0.0, 1.0, 1.0),
        ] {
            let t = g(Some(r), true);
            assert!(t.contains("split=3"), "{r:?}");
        }
        // Pantalla dividida (VerticalWebcam).
        let tw = |r| {
            vertical_graph(
                OutputFormat::VerticalWebcam,
                webcam_opts(r, true),
                "0:v",
                "v",
                "vout",
            )
            .unwrap_or_default()
        };
        let t = tw(Some(rect));
        assert!(t.starts_with("[0:v]split=2[va][vb];[va]crop=w="), "{t}");
        assert!(t.contains("scale=1080:1344:flags=bicubic,setsar=1[vg]"));
        assert!(t.contains("scale=1080:576:flags=bicubic,setsar=1[vc]"));
        assert!(t.contains("[vc][vg]vstack=inputs=2[vout]"));
        assert!(!t.contains("overlay") && !t.contains("boxblur"));
        assert!(t.ends_with("[vout]"));
        assert!(!t.contains(' '));
        // Sin webcam: el juego a pantalla completa.
        let full = tw(None);
        assert!(full.starts_with("[0:v]crop=w="));
        assert!(full.ends_with("scale=1080:1920:flags=bicubic,setsar=1[vout]"));
        assert!(!full.contains("vstack"));
        // Webcam abajo.
        let bottom = PortraitLayout {
            cam_on_top: false,
            ..PortraitLayout::default_for(Some(rect), 16.0 / 9.0)
        };
        let pg = portrait_graph(bottom, "0:v", "v", "vout");
        assert!(pg.contains("[vg][vc]vstack=inputs=2[vout]"));
        // Otra fracción: franjas 960 + 960 y recortes por rectángulo.
        let half = PortraitLayout {
            cam_fraction: 0.5,
            ..PortraitLayout::default_for(Some(rect), 16.0 / 9.0)
        }
        .normalized(16.0 / 9.0);
        let pg = portrait_graph(half, "0:v", "v", "vout");
        assert!(pg.contains("scale=1080:960:flags=bicubic,setsar=1[vg]"));
        assert!(pg.contains("scale=1080:960:flags=bicubic,setsar=1[vc]"));
        let cam = half.cam.unwrap_or(rect);
        assert!(pg.contains(&format!("crop=w=trunc(iw*{:.5}/2)*2", cam.w)));
        assert!(pg.contains(&format!("x=trunc(iw*{:.5}/2)*2", half.game.x)));
        // El diseño explícito manda sobre el webcam suelto.
        let o = VerticalOpts {
            layout: Some(bottom),
            ..webcam_opts(None, true)
        };
        let pg = vertical_graph(OutputFormat::VerticalWebcam, o, "0:v", "v", "vout");
        assert_eq!(pg, Some(portrait_graph(bottom, "0:v", "v", "vout")));
        // Sin rect (o inválido) degrada a VerticalBlur.
        let blur = vertical_graph(
            OutputFormat::VerticalBlur,
            VerticalOpts::default(),
            "0:v",
            "v",
            "vout",
        );
        for r in [
            None,
            Some(NormRect::new(0.5, 0.5, 0.0, 0.1)),
            Some(NormRect::new(f32::NAN, 0.0, 0.2, 0.2)),
            Some(NormRect::new(1.5, 0.0, 0.2, 0.2)),
        ] {
            assert_eq!(Some(g(r, true)), blur, "{r:?}");
        }
    }

    fn make_lavfi_source(paths: &FfmpegPaths, size: &str, secs: u32, tag: &str) -> Option<PathBuf> {
        let src = std::env::temp_dir().join(format!("sc_{tag}_{}.mp4", std::process::id()));
        hidden_command(&paths.ffmpeg)
            .args(["-hide_banner", "-nostdin", "-v", "error", "-y"])
            .args(["-f", "lavfi", "-i"])
            .arg(format!("testsrc=size={size}:rate=30:duration={secs}"))
            .args(["-f", "lavfi", "-i"])
            .arg(format!("sine=frequency=440:duration={secs}"))
            .args(["-c:v", "libx264", "-preset", "ultrafast", "-c:a", "aac"])
            .args(["-shortest"])
            .arg(&src)
            .status()
            .ok()
            .filter(|s| s.success())
            .map(|_| src)
    }

    #[test]
    fn integration_vertical_webcam() {
        let Ok(paths) = crate::media::ffmpeg::resolve(None) else {
            return;
        };
        let Some(src) = make_lavfi_source(&paths, "1920x1080", 2, "wc_src") else {
            return;
        };
        let out_dir = std::env::temp_dir().join(format!("sc_wc_out_{}", std::process::id()));
        let sug = ClipSuggestion {
            start_sec: 0.0,
            end_sec: 2.0,
            title: "w".into(),
            reason: String::new(),
        };
        let rects = [
            Some(NormRect::new(0.725, 0.743, 0.275, 0.257)),
            Some(NormRect::new(0.8, 0.0, 0.1, 0.9)),
            None,
        ];
        let formats = [
            OutputFormat::VerticalWebcam,
            OutputFormat::VerticalWebcamFull,
        ];
        for (i, (webcam, format)) in rects
            .into_iter()
            .flat_map(|r| formats.map(|f| (r, f)))
            .enumerate()
        {
            for hide in [true, false] {
                let o = ExportOptions {
                    reencode: false,
                    format,
                    use_gpu: false,
                    webcam,
                    hide_webcam: hide,
                    layout: None,
                };
                let cancel = AtomicBool::new(false);
                let r = export_clip(&paths, &src, &out_dir, i + 1, &sug, &o, &mut ctx(&cancel));
                let Ok(r) = r else {
                    panic!("webcam export failed ({webcam:?}, hide={hide}): {r:?}");
                };
                assert_eq!(probe_size(&paths, &r.path), "1080x1920", "{webcam:?}");
            }
        }
        let _ = std::fs::remove_file(&src);
        let _ = std::fs::remove_dir_all(&out_dir);
    }

    /// Prueba manual con un VOD real:
    /// `SC_REAL_VOD=... SC_REAL_OUT=... cargo test real_vod -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn real_vod_webcam() {
        let (Ok(vod), Ok(out)) = (std::env::var("SC_REAL_VOD"), std::env::var("SC_REAL_OUT"))
        else {
            return;
        };
        let Ok(paths) = crate::media::ffmpeg::resolve(None) else {
            return;
        };
        let start: f64 = std::env::var("SC_REAL_START")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(1265.0);
        let sug = ClipSuggestion {
            start_sec: start,
            end_sec: start + 20.0,
            title: "webcam_test".into(),
            reason: String::new(),
        };
        let o = ExportOptions {
            reencode: false,
            format: if std::env::var("SC_REAL_FULL").is_ok() {
                OutputFormat::VerticalWebcamFull
            } else {
                OutputFormat::VerticalWebcam
            },
            use_gpu: std::env::var("SC_REAL_GPU").is_ok(),
            webcam: Some(NormRect::new(0.725, 0.743, 0.275, 0.257)),
            hide_webcam: true,
            layout: None,
        };
        let cancel = AtomicBool::new(false);
        let t = std::time::Instant::now();
        let r = export_clip(
            &paths,
            Path::new(&vod),
            Path::new(&out),
            1,
            &sug,
            &o,
            &mut ctx(&cancel),
        );
        println!("tiempo: {:.1}s -> {r:?}", t.elapsed().as_secs_f64());
        assert!(r.is_ok());
    }

    /// Prueba manual del diseño dividido con un VOD real:
    /// `SC_REAL_VOD=... SC_REAL_OUT=... [SC_REAL_START=1265] [SC_REAL_GAME_X=0.10] cargo test real_vod_split -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn real_vod_split() {
        let (Ok(vod), Ok(out)) = (std::env::var("SC_REAL_VOD"), std::env::var("SC_REAL_OUT"))
        else {
            return;
        };
        let Ok(paths) = crate::media::ffmpeg::resolve(None) else {
            return;
        };
        let start: f64 = std::env::var("SC_REAL_START")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(1265.0);
        let Ok((w, h)) = crate::media::ffmpeg::probe_video_size(&paths, Path::new(&vod)) else {
            panic!("no se pudo leer el tamaño");
        };
        let cam = NormRect::new(0.728125, 0.7416667, 0.27031255, 0.25833333);
        let mut layout = PortraitLayout::default_for(Some(cam), w as f32 / h as f32);
        if let Some(x) = std::env::var("SC_REAL_GAME_X")
            .ok()
            .and_then(|v| v.parse::<f32>().ok())
        {
            layout.game.x = x;
        }
        println!("layout: {layout:?}");
        let sug = ClipSuggestion {
            start_sec: start,
            end_sec: start + 20.0,
            title: "split_test".into(),
            reason: String::new(),
        };
        let o = ExportOptions {
            reencode: false,
            format: OutputFormat::VerticalWebcam,
            use_gpu: std::env::var("SC_REAL_GPU").is_ok(),
            webcam: Some(cam),
            hide_webcam: true,
            layout: Some(layout),
        };
        let cancel = AtomicBool::new(false);
        let r = export_clip(
            &paths,
            Path::new(&vod),
            Path::new(&out),
            1,
            &sug,
            &o,
            &mut ctx(&cancel),
        );
        println!("{r:?}");
        assert!(r.is_ok());
    }

    fn probe_size(paths: &FfmpegPaths, file: &Path) -> String {
        hidden_command(&paths.ffprobe)
            .args([
                "-v",
                "error",
                "-select_streams",
                "v:0",
                "-show_entries",
                "stream=width,height",
                "-of",
                "csv=s=x:p=0",
            ])
            .arg(file)
            .output()
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
            .unwrap_or_default()
    }

    #[test]
    fn integration_vertical() {
        let Ok(paths) = crate::media::ffmpeg::resolve(None) else {
            return;
        };
        let sug = ClipSuggestion {
            start_sec: 0.0,
            end_sec: 2.0,
            title: "v".into(),
            reason: String::new(),
        };
        for size in ["1280x720", "720x1280", "720x720"] {
            let src =
                std::env::temp_dir().join(format!("sc_vert_src_{}_{size}.mp4", std::process::id()));
            let ok = hidden_command(&paths.ffmpeg)
                .args(["-hide_banner", "-nostdin", "-v", "error", "-y"])
                .args(["-f", "lavfi", "-i"])
                .arg(format!("testsrc=size={size}:rate=25:duration=2"))
                .args(["-f", "lavfi", "-i", "sine=frequency=440:duration=2"])
                .args(["-c:v", "libx264", "-preset", "ultrafast", "-c:a", "aac"])
                .args(["-shortest"])
                .arg(&src)
                .status()
                .map(|s| s.success())
                .unwrap_or(false);
            if !ok {
                return;
            }
            let out_dir =
                std::env::temp_dir().join(format!("sc_vert_out_{}_{size}", std::process::id()));
            for format in [OutputFormat::VerticalCrop, OutputFormat::VerticalBlur] {
                let o = ExportOptions {
                    reencode: false,
                    format,
                    use_gpu: true,
                    webcam: None,
                    hide_webcam: true,
                    layout: None,
                };
                let cancel = AtomicBool::new(false);
                let r = export_clip(&paths, &src, &out_dir, 1, &sug, &o, &mut ctx(&cancel));
                let Ok(r) = r else {
                    panic!("vertical export failed ({format:?}, {size})");
                };
                assert_eq!(
                    probe_size(&paths, &r.path),
                    "1080x1920",
                    "{format:?} {size}"
                );
            }
            let _ = std::fs::remove_file(&src);
            let _ = std::fs::remove_dir_all(&out_dir);
        }
    }

    #[test]
    fn invalid_times_rejected() {
        let paths = FfmpegPaths {
            ffmpeg: "x".into(),
            ffprobe: "x".into(),
            ffplay: None,
        };
        let sug = ClipSuggestion {
            start_sec: 5.0,
            end_sec: 5.0,
            title: "t".into(),
            reason: String::new(),
        };
        let cancel = AtomicBool::new(false);
        let r = export_clip(
            &paths,
            Path::new("in.mp4"),
            Path::new("."),
            1,
            &sug,
            &opts(false),
            &mut ctx(&cancel),
        );
        assert!(matches!(r, Err(MediaError::InvalidMedia(_))));
    }
}
