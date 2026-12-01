#!/usr/bin/env bash
# Instala cosmic-term-lens y cosmic-lens-bridge en tu PC (Pop!_OS 24.04) SIN tocar
# ni reemplazar la terminal del sistema (/usr/bin/cosmic-term ni su .desktop).
#
# Características de seguridad:
#   - Descarga binarios y SHA256SUMS directamente desde GitHub Releases (sin ejecutar scripts remotos por SSH).
#   - Verifica SHA-256, `ldd` (0 librerías faltantes) y `--version` en /tmp antes de instalar.
#   - Instala en paralelo como `~/.local/bin/cosmic-term-lens` + lanzador separado `COSMIC Terminal (Lens)`.
#   - Deja `~/.local/bin/cosmic-lens-update` autocontenido con `--rollback` y `--diag` (gdb).
set -euo pipefail

REPO="doctorpos/cosmic-term"
TAG="lens-latest"
BASE_URL="https://github.com/${REPO}/releases/download/${TAG}"
BIN_DIR="$HOME/.local/bin"
APP_DIR="$HOME/.local/share/applications"
SYS_DIR="$HOME/.config/systemd/user"
STATE_DIR="$HOME/.local/state/herdr-lens"

mkdir -p "$BIN_DIR" "$APP_DIR" "$SYS_DIR" "$STATE_DIR"
chmod 700 "$STATE_DIR"

do_rollback() {
  echo "==> Revirtiendo instalación de cosmic-term-lens..."
  rm -f \
    "$BIN_DIR/cosmic-term-lens" \
    "$BIN_DIR/cosmic-term" \
    "$BIN_DIR/cosmic-lens-bridge" \
    "$APP_DIR/com.herdr.CosmicTermLens.desktop" \
    "$APP_DIR/com.system76.CosmicTerm.desktop"
  if systemctl --user is-active herdr-lens-bridge.service >/dev/null 2>&1 || systemctl --user is-enabled herdr-lens-bridge.service >/dev/null 2>&1; then
    systemctl --user disable --now herdr-lens-bridge.service || true
  fi
  rm -f "$SYS_DIR/herdr-lens-bridge.service"
  systemctl --user daemon-reload || true
  echo "Listo. Queda activa la terminal del sistema (/usr/bin/cosmic-term)."
  exit 0
}

do_diag() {
  if ! command -v gdb >/dev/null 2>&1; then
    echo "ERROR: instala gdb primero (sudo apt install gdb) para capturar el backtrace." >&2
    exit 1
  fi
  local bin="${1:-$BIN_DIR/cosmic-term-lens}"
  local log="$STATE_DIR/gdb-backtrace-$(date +%Y%m%d-%H%M%S).log"
  echo "==> Lanzando $bin bajo gdb (log en $log)..."
  RUST_BACKTRACE=full gdb -batch \
    -ex "set pagination off" \
    -ex "run" \
    -ex "info threads" \
    -ex "thread apply all bt" \
    --args "$bin" 2>&1 | tee "$log"
  echo "==> Log guardado en: $log"
  exit 0
}

case "${1:-}" in
  --rollback) do_rollback ;;
  --diag) do_diag "${2:-}" ;;
  -h|--help)
    echo "Uso: cosmic-lens-update [--rollback | --diag [ruta-binario]]"
    exit 0
    ;;
esac

TMP="$(mktemp -d)"
trap 'rm -rf "$TMP"' EXIT

echo "==> Descargando binarios verificados desde ${REPO} (${TAG})..."
curl -fsSL "${BASE_URL}/SHA256SUMS" -o "$TMP/SHA256SUMS"
curl -fsSL "${BASE_URL}/cosmic-term-linux-x86_64" -o "$TMP/cosmic-term-linux-x86_64"
curl -fsSL "${BASE_URL}/cosmic-lens-bridge-linux-x86_64" -o "$TMP/cosmic-lens-bridge-linux-x86_64"

echo "==> Verificando SHA-256..."
(cd "$TMP" && sha256sum -c SHA256SUMS)

chmod +x "$TMP/cosmic-term-linux-x86_64" "$TMP/cosmic-lens-bridge-linux-x86_64"

echo "==> Verificando compatibilidad ABI y ejecución previa..."
for bin in "$TMP/cosmic-term-linux-x86_64" "$TMP/cosmic-lens-bridge-linux-x86_64"; do
  if ldd "$bin" 2>&1 | grep -qiE "not found"; then
    echo "ERROR: $bin requiere librerías/glibc incompatibles. Cancelado sin tocar nada." >&2
    ldd "$bin" >&2 || true
    exit 1
  fi
  if ! "$bin" --version; then
    echo "ERROR: $bin falló --version. Cancelado sin tocar nada." >&2
    exit 1
  fi
done

# Instalación atómica en paralelo: NUNCA pisa ~/.local/bin/cosmic-term ni el .desktop del sistema.
install -Dm755 "$TMP/cosmic-term-linux-x86_64" "$BIN_DIR/cosmic-term-lens.new"
mv -f "$BIN_DIR/cosmic-term-lens.new" "$BIN_DIR/cosmic-term-lens"

install -Dm755 "$TMP/cosmic-lens-bridge-linux-x86_64" "$BIN_DIR/cosmic-lens-bridge.new"
mv -f "$BIN_DIR/cosmic-lens-bridge.new" "$BIN_DIR/cosmic-lens-bridge"

# Lanzador propio e independiente; la terminal del sistema (/usr/bin/cosmic-term) queda intacta.
cat > "$APP_DIR/com.herdr.CosmicTermLens.desktop.new" <<DESKTOP
[Desktop Entry]
Name=COSMIC Terminal (Lens)
Comment=COSMIC Terminal paralelo con Kitty Graphics, visor HD nativo GPU y RAG
Type=Application
Exec=$BIN_DIR/cosmic-term-lens %F
Terminal=false
Categories=System;TerminalEmulator;
Icon=com.system76.CosmicTerm
StartupNotify=true
StartupWMClass=com.system76.CosmicTerm
DESKTOP
mv -f "$APP_DIR/com.herdr.CosmicTermLens.desktop.new" "$APP_DIR/com.herdr.CosmicTermLens.desktop"

# Limpia cualquier unidad antigua basada en túnel TCP 7420 o wrapper legacy TCP.
if systemctl --user is-enabled herdr-lens-tunel.service >/dev/null 2>&1; then
  systemctl --user disable --now herdr-lens-tunel.service || true
fi
rm -f "$SYS_DIR/herdr-lens-tunel.service" "$APP_DIR/herdr-lens.desktop"
if [[ -f "$BIN_DIR/lens" ]] && grep -q "7420" "$BIN_DIR/lens" 2>/dev/null; then
  rm -f "$BIN_DIR/lens"
fi

# Servicio permanente en tu PC: expone socket Unix 0600 multiplexado por SSH stdio (cero TCP).
cat > "$SYS_DIR/herdr-lens-bridge.service" <<UNIT
[Unit]
Description=Puente Unix 0600 de COSMIC Terminal (Lens) hacia herdr-lens (SSH stdio, sin TCP)
Wants=network-online.target
After=network-online.target

[Service]
Type=simple
ExecStart=$BIN_DIR/cosmic-lens-bridge
Environment=COSMIC_LENS_SSH_HOST=${COSMIC_LENS_SSH_HOST:-my-vps}
Environment="COSMIC_LENS_REMOTE_CMD=~/.local/bin/herdr-lens --bridge"
Restart=always
RestartSec=3
MemoryMax=96M
NoNewPrivileges=yes

[Install]
WantedBy=default.target
UNIT

systemctl --user daemon-reload
systemctl --user enable --now herdr-lens-bridge.service
systemctl --user restart herdr-lens-bridge.service

# Instala este mismo script de forma autocontenida en la laptop (NO hace ssh ... | bash).
if [[ -r "${BASH_SOURCE[0]:-}" && -f "${BASH_SOURCE[0]:-}" ]]; then
  SRC_REAL="$(realpath -m "${BASH_SOURCE[0]}")"
  DST_REAL="$(realpath -m "$BIN_DIR/cosmic-lens-update")"
  if [[ "$SRC_REAL" != "$DST_REAL" ]]; then
    install -Dm755 "${BASH_SOURCE[0]}" "$BIN_DIR/cosmic-lens-update.new"
    mv -f "$BIN_DIR/cosmic-lens-update.new" "$BIN_DIR/cosmic-lens-update"
  fi
fi

echo
echo "==> Probando puente SSH extremo a extremo..."
systemctl --user is-active herdr-lens-bridge.service || true
ls -la "$STATE_DIR/lens.sock" 2>/dev/null || true
python3 - "$STATE_DIR/lens.sock" <<'PY' || true
import json, socket, struct, sys, time
sock_path = sys.argv[1]
for attempt in range(1, 11):
    try:
        t0 = time.perf_counter()
        s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        s.settimeout(3.0)
        s.connect(sock_path)
        req = json.dumps({"id": 1, "op": "ping"}).encode()
        s.sendall(struct.pack(">I", len(req)) + req)
        hdr = s.recv(4)
        if len(hdr) < 4:
            s.close()
            time.sleep(0.5)
            continue
        n = struct.unpack(">I", hdr)[0]
        body = s.recv(n)
        s.close()
        resp = json.loads(body.decode())
        if resp.get("kind") == "pong":
            dt = (time.perf_counter() - t0) * 1000.0
            print(f"OK: puente SSH respondio pong (herdr-lens {resp.get('version')}) en {dt:.1f} ms")
            sys.exit(0)
        print(f"Intento {attempt}: {resp}")
    except Exception as exc:
        if attempt == 10:
            print(f"AVISO: el puente aun no respondio ping tras {attempt} intentos: {exc}")
    time.sleep(0.5)
PY

echo
echo "Instalado en paralelo SIN tocar tu /usr/bin/cosmic-term:"
echo "  - Binario nuevo:   $BIN_DIR/cosmic-term-lens"
echo "  - Lanzador propio: COSMIC Terminal (Lens)"
echo "  - Diagnóstico gdb: cosmic-lens-update --diag"
echo "  - Revertir todo:   cosmic-lens-update --rollback"
