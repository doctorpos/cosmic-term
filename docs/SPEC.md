# Especificación Formal — Herdr Lens + `cosmic-term` GPU Nativo

## 1. Diseño Axiomático (MIT — Axioma de Independencia)

Cada requisito funcional (FR) se asigna a un único parámetro de diseño (DP) desacoplado, de modo que la matriz de diseño es triangular inferior (sin ciclos ni acoplamientos ocultos):

| FR | Requisito Funcional | DP | Parámetro de Diseño | Módulo / Repo |
|---|---|---|---|---|
| FR1 | Renderizar imágenes 1:1 en píxeles dentro de sesiones Herdr y apps CLI en `cosmic-term` | DP1 | Interceptor determinista de APC Kitty Graphics (`\x1b_G...\x1b\\`) + `CSI 16 t` en el lazo PTY y tienda GPU acotada en `wgpu` | `doctorpos/cosmic-term` (`feat/kitty-graphics`, `crates/cosmic-kitty-core`) |
| FR2 | Transportar metadatos, archivos, RAG y medios entre VPS y PC sin puertos TCP en loopback ni debilitar `sshd` | DP2 | Protocolo binario multiplexado con tramas acotadas (`u32 len + JSON/bytes`) sobre `ssh -T <host> herdr-lens --bridge` expuesto localmente en socket Unix `0600` (`~/.local/state/herdr-lens/lens.sock`) | `doctorpos/herdr-lens` (`src/bridge.rs`) + `cosmic-lens-bridge` |
| FR3 | Impedir fugas de secretos, escapes por symlink, SSRF y escalación desde salida hostil de terminal | DP3 | Política de seguridad `#![forbid(unsafe_code)]`: `canonicalize` + denylist antes de abrir FD (en VPS y en lectura local del PC), validación de URL sin metadata/link-local, y cero ejecución de comandos desde secuencias de escape | `herdr-lens/src/security.rs` + `cosmic-lens-core/src/security.rs` |
| FR4 | Mostrar tarjetas flotantes estilo Wikipedia ancladas al píxel de la palabra sin carreras de hover ni bloqueo del teclado | DP4 | Máquina de estados determinista `LensMachine` con `request_id` monótono, debounce, cancelación explícita y caché LRU acotado por `CACHE_MAX_BYTES` | `cosmic-lens-core/src/state.rs` (verificado por `LensProtocol.tla`) |
| FR5 | Visualizar imágenes HD, PDF, Markdown, código, diffs, carpetas, grafo ontológico RAG, lector web limpio y video en 100% Rust + `wgpu` sin motor web | DP5 | Decodificadores puros en Rust (`image`, `resvg`, `hayro` PDF, lector HTML estructurado, layout determinista de grafo RAG) + decodificación de video aislada en subproceso acotado (`ffmpeg` pipe) | `cosmic-lens-core/src/{render,pdf,web,video,graph}.rs` |
| FR6 | Integrar popover y panel RAG en `cosmic-term` manteniendo bajo costo de rebase contra `pop-os/cosmic-term` | DP6 | Adaptador delgado (`src/lens_adapter.rs`) acoplado por eventos de hover en `terminal_box.rs` y `widget::stack` en `main.rs`, con atajos compatibles con teclado `latam` (sin `[`, `PageUp`/`PageDown` ni `Ctrl+z`) | `doctorpos/cosmic-term` (`feat/lens`) |

---

## 2. Separación estricta: Demostrado vs. Probado vs. Medido

- **Demostrado (verificación formal TLC sobre modelos TLA+):**
  1. `LensProtocol.tla`:
     - `NeverBlocksTty`: el hilo/bucle de teclado nunca entra en estado de bloqueo esperando red o decodificación.
     - `CacheStrictlyBounded`: `TotalBytes(cache) <= MAX_CACHE_BYTES` en todo estado alcanzable.
     - `NoStaleResponseShown`: toda respuesta que entra a estado visible (`showing`/`pinned`) corresponde exactamente al `activeReqId` y `activeTarget` vigentes; una respuesta tardía de un hover cancelado nunca se muestra.
     - `MonotonicReqIds`: los identificadores de solicitud crecen estrictamente sin reutilización.
  2. `KittyGraphics.tla`:
     - `GpuMemoryStrictlyBounded`: la suma de bytes en la tienda de texturas nunca excede `MAX_STORE_BYTES`.
     - `NoDanglingPlacements`: toda colocación visible referencia una imagen existente en la tienda.
     - `PendingChunkBounded`: el búfer de transmisión por fragmentos nunca excede `MAX_IMAGE_BYTES`.
  3. Cada modelo se verifica en CI en dos modos: `reglas.cfg` (`CHECK_GUARDS = TRUE`, debe pasar con 0 violaciones) y `sin-comprobar.cfg` (`CHECK_GUARDS = FALSE`, debe fallar demostrando que las invariantes detectan regresiones reales).

- **Probado (pruebas de propiedades `proptest` y caja negra en Rust):**
  - Parser de tramas binarias del puente (`bridge.rs` y `cosmic-lens-core`): invariante de round-trip, rechazo determinista de tramas > `MAX_FRAME_BYTES` (16 MiB), cero pánicos ante bytes arbitrarios.
  - Parser de secuencias Kitty Graphics (`cosmic-kitty-core`): cero pánicos ante flujos byte-a-byte arbitrarios, preservación exacta de bytes normales de terminal, límite estricto de memoria.
  - Política de rutas y URLs (`security.rs`): rechazo de symlinks hacia `.env`, `~/.ssh`, `~/.dsh`, `~/.config/code-graph-rag`, `/etc/shadow`, `/proc`, y bloqueo de SSRF.
  - Layout determinista del grafo ontológico RAG: idénticas coordenadas `(x, y)` ante la misma entrada (cero aleatoriedad).

- **Medido (presupuestos objetivos):**
  - VPS `herdr-lens`: <= 32 MB RSS en reposo para todas las sesiones Herdr (~8 MB medidos en v0.1).
  - PC `cosmic-lens-core` caché LRU: tope duro `64 MiB` (configurable, nunca excedido).
  - PC tienda Kitty Graphics GPU: tope duro `64 MiB` por instancia de terminal.
  - Latencia desde caché en PC: < 16 ms (1 cuadro a 60 Hz); bloqueo de TTY: 0 ms.
  - Espacio de compilación en PC: 0 B (compilación exclusiva en GitHub Actions; descarga solo del binario final con SHA-256).

---

## 3. Protocolo Multiplexado sobre Socket Unix `0600` y SSH `stdio`

### 3.1 Framing en el cable
Cada mensaje es una trama prefijada por longitud:
```
+--------------------+---------------------------------------+
| length: u32 (BE)   | payload: UTF-8 JSON (o binario raw)   |
+--------------------+---------------------------------------+
```
- Límite máximo por trama: `MAX_FRAME_BYTES = 16 * 1024 * 1024` (16 MiB). Cualquier trama con `length == 0` o `length > MAX_FRAME_BYTES` cierra la conexión con error de protocolo.
- En el VPS, `herdr-lens` escucha en `$XDG_RUNTIME_DIR/herdr-lens.sock` (permisos `0600`, directorio `0700`). Opcionalmente conserva `127.0.0.1:7420` solo si `HERDR_LENS_ENABLE_TCP=1` (desactivado por defecto en modo estricto).
- El subcomando `herdr-lens --bridge` conecta `stdin`/`stdout` directamente al socket Unix del demonio local en el VPS (con reintento acotado y cierre limpio en EOF).
- En el PC, `cosmic-lens-bridge` (`systemd --user`) crea `~/.local/state/herdr-lens/lens.sock` (`0600`) y multiplexa clientes locales de `cosmic-term` sobre una sola sesión persistente `ssh -T -o BatchMode=yes <host> ~/.local/bin/herdr-lens --bridge`, sin requerir port-forwarding TCP en `sshd`.

### 3.2 Mensajes tipados (`WireRequest` / `WireResponse`)
Todas las solicitudes llevan `id: u64` monótono para multiplexación y cancelación (`Cancel { target_id }`):
- `Ping` -> `Pong { version, uptime_seconds, rss_kb }`
- `State` -> `State { herdr, captures, home }`
- `Inspect { path, cwd }` -> `Inspect(FileInspectResponse)`
- `ReadBytes { path, offset, max_bytes }` -> `Bytes { mime, total_size, offset, data_b64, eof }`
- `VideoMeta { path }` -> `VideoMeta { width, height, duration_ms, fps, codec }`
- `VideoFrame { path, timestamp_ms, max_width }` -> `VideoFrame { timestamp_ms, width, height, rgba_or_jpeg_b64, format }`
- `RagStatus` -> `RagStatus(Value)`
- `RagSearch { query, semantic }` -> `RagSearch(HybridSearchResponse)`
- `RagGraph { query }` -> `RagGraph(OntologyGraph)`
- `RagSource { repo, path, start, lines }` -> `RagSource(Value)`
- `WebRead { url }` -> `WebRead(WebPreview)`
- `Cancel { target_id }` -> `Cancelled { target_id }`

---

## 4. Modelo de Amenazas y Frontera de Seguridad

1. **Salida de terminal no confiable (prompt injection / salida de comandos):**
   - El parser de Kitty Graphics solo acepta formatos de imagen conocidos (`f=24, 32, 100`), rechaza `t=f`/`t=t`/`t=s` hacia rutas arbitrarias del PC (solo acepta `t=d` directo o archivos temporales estrictamente creados por Herdr bajo su prefijo verificado si es local; en remoto SSH solo `t=d`), y jamás ejecuta comandos ni abre archivos del PC a pedido de una secuencia de escape.
   - El detector de hover de `cosmic-term` solo lee la cadena visible bajo el cursor del usuario (acción humana explícita) y la somete a la política de rutas antes de leer o consultar.
2. **Aislamiento de secretos:**
   - Tanto el VPS (`herdr-lens/src/security.rs`) como el lector local opcional en el PC (`cosmic-lens-core/src/security.rs`) aplican `canonicalize()` y `is_blocked_path()` antes de abrir cualquier descriptor.
3. **Aislamiento de fallos en medios:**
   - Imágenes, SVG y PDF se decodifican en Rust puro (`#![forbid(unsafe_code)]` en los módulos propios).
   - Video se decodifica fuera de proceso (`ffmpeg`) con límites estrictos de resolución, memoria y tiempo por cuadro; un archivo corrupto jamás puede tumbar `cosmic-term`.

---

## 5. Atajos compatibles con teclado `latam` (sin `[`, `PageUp`/`PageDown` ni `Ctrl+z`)

- **Hover sobre ruta/URL/enlace OSC 8:** abre tarjeta flotante tras 180 ms sin robar foco del teclado.
- **`Ctrl+Shift+Space` o `Ctrl+Shift+K`:** abre/cierra el panel nativo GPU (RAG ontológico + vectorial, archivos, bandeja Herdr y capturas).
- **`Esc`:** cierra tarjeta o panel inmediatamente.
- **`j` / `k` y `Ctrl+d` / `Ctrl+u` (o rueda del mouse):** desplazamiento dentro de tarjeta o panel.
- **`p`:** fijar/soltar tarjeta flotante.
- **`o`:** abrir URL externa en navegador del sistema solo si se requiere JS interactivo.
