# stream-clipper

## Para probar la app (sin programar)

1. Descarga el repo con Code -> Download ZIP y descomprimelo.
2. Sigue las instrucciones de [COMO-USAR.txt](COMO-USAR.txt).
3. Abre `StreamClipper.exe` (ya compilado, no hace falta Rust).

Aplicación de escritorio (Rust + egui) que extrae clips de VODs de streams. Analiza el audio del video para encontrar picos de volumen y energía, pide a una IA que elija y titule los mejores momentos, y exporta los clips con ffmpeg.

## Requisitos

- Windows.
- ffmpeg (y ffprobe) en el `PATH`: `winget install Gyan.FFmpeg`
- API key de Groq o de cualquier servicio compatible con la API de OpenAI.
- Rust (edición 2024) para compilar.

## Compilar y ejecutar

```
cargo build --release
target\release\stream-clipper.exe
```

## Flujo de uso

1. En Ajustes, indica la URL base de la API, el modelo y tu API key.
2. Elige el video (VOD) y la carpeta de salida.
3. Pulsa analizar: se extrae el audio, se detectan segmentos candidatos y se consulta a la IA.
4. Revisa las sugerencias en la lista de resultados y exporta los clips elegidos.

## Opciones

- **Copia rápida vs recodificar**: la copia rápida (stream copy) es casi instantánea pero corta en fotogramas clave, así que los límites pueden no ser exactos. Recodificar da cortes precisos pero tarda más.
- **Umbral dB**: nivel de volumen a partir del cual un fragmento cuenta como pico; bájalo para detectar más candidatos y súbelo para menos.

## Configuración

Se guarda en `%APPDATA%\StreamClipper\config\config.toml` (es decir, `C:\Users\<usuario>\AppData\Roaming\StreamClipper\config\config.toml`).

## Privacidad

A la IA solo se envía un resumen JSON de métricas de audio (tiempos, niveles); nunca el video ni el audio. La API key se guarda **en texto plano** en el archivo de configuración local, así que no lo compartas.

## Arquitectura

- `src/models.rs`: tipos compartidos y eventos de progreso.
- `src/config.rs`: carga, guardado y validación de la configuración.
- `src/ai.rs`: cliente de la API de IA y parseo de sugerencias.
- `src/pipeline.rs`: orquestación en hilo aparte (análisis, IA, exportación).
- `src/media/`: `ffmpeg` (localización y ejecución), `analysis` (métricas de audio), `export` (corte de clips).
- `src/ui/`: interfaz egui (`settings`, `main_panel`, `results`).
