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
2. Elige el video (VOD) en **Video de entrada** y la **Carpeta de salida**.
3. Pulsa **Analizar video**: se extrae el audio, se detectan segmentos candidatos y se consulta a la IA.
4. Revisa la lista (**Revisión de clips**): desmarca los clips que no quieras, edita los títulos y usa **▶ Vista previa** para ver cada tramo (requiere `ffplay`, incluido con ffmpeg).
5. En **Exportar**, elige el **Formato**:
   - **Original (16:9)**: para YouTube.
   - **Vertical 9:16 – recorte al centro** / **Vertical 9:16 – fondo desenfocado**: para TikTok, Shorts y Reels. El fondo desenfocado es lo recomendado para juegos. El vertical siempre recodifica, así que tarda más.
   - **Vertical 9:16 – estilo Twitch (webcam arriba)**: el juego recortado al centro a pantalla completa y tu webcam encima, arriba (como los clips de Twitch). **Vertical 9:16 – webcam arriba + juego completo**: webcam arriba y el juego entero (16:9) debajo sobre un fondo desenfocado; útil si la acción se sale del centro. Con la casilla **Ocultar la webcam dentro del juego** se tapa la webcam que aparece en el propio juego para que tu cara no salga dos veces.
   - Para los dos formatos con webcam, pulsa **Configurar webcam…** (en Configuración o junto al formato; hace falta tener elegido un video): se muestra un fotograma, **arrastra un rectángulo** sobre tu webcam y pulsa **Guardar**. Con **Otro fotograma** (y el control de posición) puedes ver otro instante; **Borrar** quita la zona guardada. Sin webcam marcada, el estilo Twitch se exporta como recorte central y el de juego completo como fondo desenfocado (se avisa en el Registro).
6. Marca **Clips sueltos** (un archivo por clip) y/o **Video resumen para YouTube** (un único video que une los clips elegidos con fundidos).
7. Pulsa **Exportar N clips**.

La aplicación **no sube nada** a redes sociales ni a YouTube: los archivos generados se suben a mano.

## Transcripción de voz

Si está activada (**Transcripción de voz** en Ajustes, activa por defecto), tras detectar los candidatos la app transcribe con Whisper (`whisper-large-v3-turbo` en Groq, `whisper-1` en OpenAI) el audio de los mejores tramos (hasta **Máx. tramos a transcribir**, 15 por defecto). La IA recibe lo dicho (voz del streamer y anunciador del juego, p. ej. "PENTAKILL") para priorizar jugadas destacadas y escribir títulos concretos. Puedes ajustar el modelo, el idioma (vacío = automático) y las palabras clave que ayudan al reconocimiento. Si tu proveedor no ofrece transcripción o falla, el análisis continúa sin ella.

## Opciones

- **Copia rápida vs recodificar**: la copia rápida (stream copy) es casi instantánea pero corta en fotogramas clave, así que los límites pueden no ser exactos. Recodificar da cortes precisos pero tarda más.
- **Umbral dB**: nivel de volumen a partir del cual un fragmento cuenta como pico; bájalo para detectar más candidatos y súbelo para menos.

## Configuración

Se guarda en `%APPDATA%\StreamClipper\config\config.toml` (es decir, `C:\Users\<usuario>\AppData\Roaming\StreamClipper\config\config.toml`).

## Privacidad

A la IA se envía un resumen JSON de métricas de audio (tiempos, niveles) y, si la transcripción está activada, el texto de los tramos candidatos. A tu proveedor se envía solo el audio de esos tramos (mono, comprimido), nunca el video; los archivos temporales se borran al terminar. Desactiva **Transcribir voz** si no quieres enviar audio. La API key se guarda **en texto plano** en el archivo de configuración local, así que no lo compartas.

## Arquitectura

- `src/models.rs`: tipos compartidos y eventos de progreso.
- `src/config.rs`: carga, guardado y validación de la configuración.
- `src/ai.rs`: cliente de la API de IA y parseo de sugerencias.
- `src/pipeline.rs`: orquestación en hilo aparte (análisis, IA, exportación).
- `src/media/`: `ffmpeg` (localización y ejecución), `analysis` (métricas de audio), `export` (corte de clips).
- `src/ui/`: interfaz egui (`settings`, `main_panel`, `results`).
