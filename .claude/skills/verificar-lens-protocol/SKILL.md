---
name: verificar-lens-protocol
description: Verifica formalmente con TLA+/TLC las máquinas de estado de herdr-lens, cosmic-lens-core y la tienda GPU Kitty Graphics. Úsala antes de cambiar el protocolo del puente, el caché LRU, la cancelación de hover o la tienda de imágenes.
---

# Verificación formal de `herdr-lens` y `cosmic-lens-core`

## Cobertura
- `src/bridge.rs` y `crates/cosmic-lens-core/src/state.rs` -> `modelo/LensProtocol.tla`
  - Propiedades: `NeverBlocksTty`, `CacheStrictlyBounded`, `NoStaleResponseShown`, `MonotonicReqIds`.
- `crates/cosmic-kitty-core/src/store.rs` -> `modelo/KittyGraphics.tla`
  - Propiedades: `GpuMemoryStrictlyBounded`, `NoDanglingPlacements`, `PendingChunkBounded`.

## Cómo correr
```bash
bash modelo/verificar.sh
```
Comprueba ambas especificaciones en modo válido (`CHECK_GUARDS = TRUE`, debe terminar con código 0) y en modo mutado (`CHECK_GUARDS = FALSE`, debe producir contraejemplo y fallar). Para visualizar el grafo de estados o el camino más corto de una violación, usa la skill `/statechart`.

## Alcance y límites
El chequeo exhaustivo cubre 2 objetivos/imágenes, `MAX_REQ = 4` y `MAX_CACHE_BYTES = 4` (suficiente para forzar colisiones de cuota y respuestas tardías fuera de orden). No reemplaza las pruebas `proptest` de parsing de bytes ni las de seguridad de rutas (`canonicalize` + denylist).
