#!/usr/bin/env bash
# Corre TLC sobre ambos modelos TLA+ en modo positivo (debe pasar) y variante rota (debe fallar).
set -euo pipefail

DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
JAVA="${JAVA_BIN:-$(command -v java || ls -d "$HOME"/.local/opt/jdk-*/bin/java 2>/dev/null | tail -n 1)}"
JAR="${TLA2TOOLS_JAR:-$HOME/.local/share/tlaplus/tla2tools.jar}"

if [[ -z "${JAVA:-}" || ! -x "$JAVA" ]]; then
  echo "error: java no encontrado (instala JDK 17+ o exporta JAVA_BIN)" >&2
  exit 1
fi
if [[ ! -f "$JAR" ]]; then
  echo "error: tla2tools.jar no encontrado en $JAR" >&2
  exit 1
fi

TMP="$(mktemp -d)"
trap 'rm -rf "$TMP"' EXIT

run_expect_pass() {
  local name="$1" cfg="$2" tla="$3"
  echo "==> [PASS] $name ($cfg)"
  "$JAVA" -XX:+UseParallelGC -cp "$JAR" tlc2.TLC \
    -deadlock -workers 2 -metadir "$TMP/$name-ok" \
    -config "$DIR/$cfg" "$DIR/$tla"
}

run_expect_fail() {
  local name="$1" cfg="$2" tla="$3"
  echo "==> [NEG]  $name ($cfg debe detectar violación)"
  set +e
  "$JAVA" -XX:+UseParallelGC -cp "$JAR" tlc2.TLC \
    -deadlock -workers 2 -metadir "$TMP/$name-bad" \
    -config "$DIR/$cfg" "$DIR/$tla" >/dev/null 2>&1
  local rc=$?
  set -e
  if [[ "$rc" -eq 0 ]]; then
    echo "FALLO: la variante rota $cfg pasó sin detectar error" >&2
    exit 1
  fi
  echo "    confirmado: variante rota rechazada con código $rc"
}

run_expect_pass "LensProtocol" "reglas.cfg" "LensProtocol.tla"
run_expect_fail "LensProtocol" "sin-comprobar.cfg" "LensProtocol.tla"
run_expect_pass "KittyGraphics" "kitty-reglas.cfg" "KittyGraphics.tla"
run_expect_fail "KittyGraphics" "kitty-sin-comprobar.cfg" "KittyGraphics.tla"
echo "Verificación formal TLA+ completa: todas las invariantes aprobadas y pruebas negativas confirmadas."
