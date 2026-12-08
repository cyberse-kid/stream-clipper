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
   El resultado se guarda por video (en la carpeta de datos de la app, hasta 50 análisis, sin la API key): si vuelves a analizar el mismo video con los mismos ajustes se reutiliza sin gastar tokens ni tiempo; marca **Analizar de nuevo (ignorar lo guardado)** para forzarlo o usa **Borrar análisis guardados** en Ajustes.
4. Revisa la lista (**Revisión de clips**): desmarca los clips que no quieras, edita los títulos y usa **▶ Vista previa** para ver cada tramo (requiere `ffplay`, incluido con ffmpeg).
5. En **Exportar**, elige el **Formato**:
   - **Original (16:9)**: para YouTube.
   - **Vertical 9:16 – recorte al centro** / **Vertical 9:16 – fondo desenfocado**: para TikTok, Shorts y Reels. El fondo desenfocado es lo recomendado para juegos. El vertical siempre recodifica, así que tarda más.
   - **Vertical 9:16 – dividido (webcam + juego)**: pantalla dividida 1080x1920 con tu webcam en una franja y el juego en la otra (como el "Diseño de retrato" de Twitch). Se ajusta con el editor visual **Diseño vertical** (ver abajo). **Vertical 9:16 – webcam arriba + juego completo**: webcam arriba y el juego entero (16:9) debajo sobre un fondo desenfocado; útil si la acción se sale del centro. Con la casilla **Ocultar la webcam dentro del juego** se tapa la webcam que aparece en el propio juego para que tu cara no salga dos veces.
   - Para los dos formatos con webcam, pulsa **Configurar webcam…** (en Configuración o junto al formato; hace falta tener elegido un video): se muestra un fotograma, **arrastra un rectángulo** sobre tu webcam y pulsa **Guardar**. Con **Otro fotograma** (y el control de posición) puedes ver otro instante; **Borrar** quita la zona guardada. Si ya hay un diseño vertical guardado, la webcam nueva también se actualiza en él. Sin webcam marcada se exporta sin webcam (recorte central o fondo desenfocado; se avisa en el Registro).
   - **Editor "Diseño vertical"** (solo con el formato *dividido*): pulsa **Editar diseño vertical…** junto al formato (diseño general) o **Diseño** en un clip de la revisión (diseño solo para ese clip; se marca con "● diseño propio" y **Usar diseño general** lo quita). A la izquierda ves el fotograma con el rectángulo **cian** (juego) y el **rosa** (webcam): arrastra el interior para moverlos y las esquinas para cambiar su tamaño (la proporción de cada franja queda bloqueada). A la derecha, la vista previa 9:16 en vivo; arrastra el **divisor** (⋮⋮⋮) para cambiar el alto de la franja de la webcam. **Solo juego / Dividido** elige si hay webcam, **Intercambiar** la pone arriba o abajo y **Restablecer** vuelve al diseño automático. El deslizador de tiempo cambia el fotograma al soltarlo (o con **Ver fotograma**); **▶** avanza reproduciendo un fotograma cada ~0,5 s. **Guardar** guarda el diseño; **Aplicar a todos los clips** (desde un clip) lo copia a todos los clips y al diseño general; **Cancelar** descarta los cambios.
   - **Exportar vertical (un clip)**: el botón **Exportar vertical** de cada clip exporta solo ese clip en vertical al instante (con su diseño propio si lo tiene; si no, con el formato vertical elegido, o dividido/desenfocado si el formato es Original), sin video resumen y sin cambiar la selección. Mientras exporta ves el progreso y **Cancelar**; al acabar, **Abrir** y **Carpeta**. Un clip a la vez; el botón principal Exportar espera a que termine.
6. Marca **Clips sueltos** (un archivo por clip) y/o **Video resumen para YouTube** (un único video que une los clips elegidos con fundidos).
7. Pulsa **Exportar N clips**.

La aplicación **no sube nada** a redes sociales ni a YouTube: los archivos generados se suben a mano.

## Transcripción de voz

Si está activada (**Transcripción de voz** en Ajustes, activa por defecto), tras detectar los candidatos la app transcribe con Whisper (`whisper-large-v3-turbo` en Groq, `whisper-1` en OpenAI) el audio de los mejores tramos (hasta **Máx. tramos a transcribir**, 15 por defecto). La IA recibe lo dicho (voz del streamer y anunciador del juego, p. ej. "PENTAKILL") para priorizar jugadas destacadas y escribir títulos concretos. Puedes ajustar el modelo, el idioma (vacío = automático) y las palabras clave que ayudan al reconocimiento. Si tu proveedor no ofrece transcripción o falla, el análisis continúa sin ella.

## Kills y muertes de League of Legends

Con **Detectar kills y muertes (League of Legends)** activa (por defecto), tras el análisis de audio la app busca las kills, multikills (doble, triple, cuádruple, penta), asistencias y muertes del jugador, de forma local y sin red:

- ffmpeg decodifica solo los fotogramas clave (~1 cada 2 s) y entrega la franja del K/D/A del HUD (arriba a la derecha) ampliada y una miniatura.
- El K/D/A se lee con el OCR de Windows (`Windows.Media.Ocr`, hace falta un idioma de OCR instalado; es-ES/es-MX/en-US). La zona se localiza sola con varios fotogramas; se puede forzar con `lol_kda_rect` en el `config.toml` (coordenadas normalizadas 0..1). Una lectura nueva debe repetirse y ser coherente (monótona; 0/0/0 = nueva partida), y se confirma con una segunda pasada de OCR.
- Kill = sube K; kills a ≤10 s forman multikill; muerte = sube D, y el instante exacto lo marca la pantalla en grises (caída de saturación, sin contar webcam ni HUD); asistencia = sube A.
- Cada evento se convierte en un candidato (kill [-15 s, +5 s], multikill [primera -12 s, última +6 s], muerte [-20 s, +3 s]) y se fusiona con los candidatos de audio que se solapan. Pesan más que el audio (multikill > kill > muerte) y la IA recibe el evento como un hecho del juego.
- En **Ver momentos detectados** se ve el evento (⚔ kill, ☠ muerte) con el filtro **Solo kills / muertes**, y hay botones **Añadir todas las kills** / **Añadir todas las muertes**.

Coste medido en un VOD de 1h55 (1080p60, 6,3 GB): ~90 s con una build de depuración, ~100 MB de RAM de ffmpeg y ~35 MB del proceso.

Límites: solo Windows (OCR del sistema); el instante de un evento tiene una resolución de ~2 s (intervalo de fotogramas clave); si el VOD tiene fotogramas clave muy separados (>3 s) se decodifica todo y es más lento; no distingue de quién es una kill si el HUD muestra a otro jugador (espectador); si el HUD está oculto o es otro juego, se avisa en el registro y se sigue solo con el audio. De momento no hay selector visual de la zona del K/D/A: solo detección automática o `lol_kda_rect` a mano.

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
- `src/media/`: `ffmpeg` (localización y ejecución), `analysis` (métricas de audio), `lol` y `ocr` (kills/muertes por OCR del K/D/A), `export` (corte de clips).
- `src/ui/`: interfaz egui (`settings`, `main_panel`, `results`).
