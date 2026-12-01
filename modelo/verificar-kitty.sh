#!/usr/bin/env bash
set -euo pipefail
DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
JAVA="${JAVA_BIN:-$(command -v java || ls -d "$HOME"/.local/opt/jdk-*/bin/java 2>/dev/null | tail -n 1)}"
JAR="${TLA2TOOLS_JAR:-$HOME/.local/share/tlaplus/tla2tools.jar}"
TMP="$(mktemp -d)"
trap 'rm -rf "$TMP"' EXIT

echo "==> [PASS] KittyGraphics (kitty-reglas.cfg)"
"$JAVA" -XX:+UseParallelGC -cp "$JAR" tlc2.TLC \
  -deadlock -workers 2 -metadir "$TMP/ok" \
  -config "$DIR/kitty-reglas.cfg" "$DIR/KittyGraphics.tla"

echo "==> [NEG]  KittyGraphics (kitty-sin-comprobar.cfg debe detectar violación)"
set +e
"$JAVA" -XX:+UseParallelGC -cp "$JAR" tlc2.TLC \
  -deadlock -workers 2 -metadir "$TMP/bad" \
  -config "$DIR/kitty-sin-comprobar.cfg" "$DIR/KittyGraphics.tla" >/dev/null 2>&1
rc=$?
set -e
if [[ "$rc" -eq 0 ]]; then
  echo "FALLO: la variante rota pasó sin detectar error" >&2
  exit 1
fi
echo "    confirmado: variante rota rechazada con código $rc"
