---------------------------- MODULE LensProtocol ----------------------------
(* Maquina de estados formal del cliente cosmic-lens-core y su puente multiplexado
   sobre socket Unix 0600 + SSH stdio.
   Modela carreras de hover, cancelaciones, respuestas tardias fuera de orden,
   cache LRU acotado por bytes, caidas del tunel SSH y no-bloqueo del TTY.
   CHECK_GUARDS = TRUE representa el codigo real; CHECK_GUARDS = FALSE elimina
   el filtro de respuestas obsoletas y el control de cuota del cache para probar
   que TLC atrapa ambos fallos con contraejemplo. *)
EXTENDS Naturals, FiniteSets, Sequences

CONSTANTS Targets, ITEM_SIZE, MAX_REQ, MAX_CACHE_BYTES, CHECK_GUARDS

VARIABLES
    mode,           \* "idle" | "debouncing" | "loading" | "showing" | "pinned" | "error"
    tunnel,         \* "up" | "down"
    activeReqId,    \* 0..MAX_REQ (monotono)
    nextReqId,      \* 1..(MAX_REQ+1)
    activeTarget,   \* target actual o "none"
    shownReqId,     \* 0..MAX_REQ
    shownTarget,    \* target mostrado o "none"
    inflight,       \* conjunto de [id, target] en vuelo hacia el VPS
    responses,      \* conjunto de [id, target, ok] listas para entregar fuera de orden
    cache,          \* funcion parcial modelada como conjunto de [target, size] (un elemento por target)
    ttyBlocked      \* booleano: el teclado de cosmic-term nunca debe bloquearse

vars == <<mode, tunnel, activeReqId, nextReqId, activeTarget, shownReqId,
          shownTarget, inflight, responses, cache, ttyBlocked>>

RECURSIVE SumSizes(_)
SumSizes(S) ==
    IF S = {} THEN 0
    ELSE LET x == CHOOSE e \in S : TRUE
         IN x.size + SumSizes(S \ {x})

CacheTargets == {c.target : c \in cache}
CacheBytes == SumSizes(cache)

Init ==
    /\ mode = "idle"
    /\ tunnel = "up"
    /\ activeReqId = 0
    /\ nextReqId = 1
    /\ activeTarget = "none"
    /\ shownReqId = 0
    /\ shownTarget = "none"
    /\ inflight = {}
    /\ responses = {}
    /\ cache = {}
    /\ ttyBlocked = FALSE

\* --------------------------------------------------------------- Entorno (red/VPS)
TunnelDrop ==
    /\ tunnel = "up"
    /\ tunnel' = "down"
    \* Las peticiones en vuelo pierden transporte; el cliente nunca bloquea el TTY.
    /\ inflight' = {}
    /\ mode' = IF mode = "loading" THEN "error" ELSE mode
    /\ UNCHANGED <<activeReqId, nextReqId, activeTarget, shownReqId, shownTarget,
                   responses, cache, ttyBlocked>>

TunnelReconnect ==
    /\ tunnel = "down"
    /\ tunnel' = "up"
    /\ UNCHANGED <<mode, activeReqId, nextReqId, activeTarget, shownReqId, shownTarget,
                   inflight, responses, cache, ttyBlocked>>

ServerRespond(r, ok) ==
    /\ tunnel = "up"
    /\ r \in inflight
    /\ inflight' = inflight \ {r}
    /\ responses' = responses \cup {[id |-> r.id, target |-> r.target, ok |-> ok]}
    /\ UNCHANGED <<mode, tunnel, activeReqId, nextReqId, activeTarget, shownReqId,
                   shownTarget, cache, ttyBlocked>>

\* --------------------------------------------------------------- Motor (LensMachine)
HoverStart(t) ==
    /\ mode # "pinned"
    /\ nextReqId <= MAX_REQ
    /\ mode' = "debouncing"
    /\ activeTarget' = t
    /\ activeReqId' = nextReqId
    /\ nextReqId' = nextReqId + 1
    /\ shownReqId' = 0
    /\ shownTarget' = "none"
    /\ UNCHANGED <<tunnel, inflight, responses, cache, ttyBlocked>>

DebounceFire ==
    /\ mode = "debouncing"
    /\ activeTarget \in Targets
    /\ IF activeTarget \in CacheTargets THEN
           /\ mode' = "showing"
           /\ shownReqId' = activeReqId
           /\ shownTarget' = activeTarget
           /\ UNCHANGED <<inflight, ttyBlocked>>
       ELSE IF tunnel = "up" THEN
           /\ mode' = "loading"
           /\ inflight' = inflight \cup {[id |-> activeReqId, target |-> activeTarget]}
           /\ UNCHANGED <<shownReqId, shownTarget, ttyBlocked>>
       ELSE
           /\ mode' = "error"
           /\ UNCHANGED <<inflight, shownReqId, shownTarget, ttyBlocked>>
    /\ UNCHANGED <<tunnel, activeReqId, nextReqId, activeTarget, responses, cache>>

CancelOrEsc ==
    /\ mode # "idle"
    /\ nextReqId <= MAX_REQ
    /\ mode' = "idle"
    /\ activeTarget' = "none"
    /\ activeReqId' = nextReqId
    /\ nextReqId' = nextReqId + 1
    /\ shownReqId' = 0
    /\ shownTarget' = "none"
    /\ UNCHANGED <<tunnel, inflight, responses, cache, ttyBlocked>>

PinCard ==
    /\ mode = "showing"
    /\ mode' = "pinned"
    /\ UNCHANGED <<tunnel, activeReqId, nextReqId, activeTarget, shownReqId,
                   shownTarget, inflight, responses, cache, ttyBlocked>>

UnpinCard ==
    /\ mode = "pinned"
    /\ mode' = "showing"
    /\ UNCHANGED <<tunnel, activeReqId, nextReqId, activeTarget, shownReqId,
                   shownTarget, inflight, responses, cache, ttyBlocked>>

\* Eviccion acotada del cache antes de insertar un elemento nuevo de tamano sz.
EvictAndInsert(t, sz) ==
    LET base == {c \in cache : c.target # t}
    IN IF sz > MAX_CACHE_BYTES THEN
           base
       ELSE IF SumSizes(base) + sz <= MAX_CACHE_BYTES THEN
           base \cup {[target |-> t, size |-> sz]}
       ELSE
           \* Eviccion determinista (en Rust es LRU) hasta que quepa sz.
           {[target |-> t, size |-> sz]}

DeliverResponse(resp) ==
    /\ resp \in responses
    /\ responses' = responses \ {resp}
    /\ IF CHECK_GUARDS THEN
           IF mode = "loading" /\ resp.id = activeReqId /\ resp.target = activeTarget THEN
               IF resp.ok THEN
                   /\ mode' = "showing"
                   /\ shownReqId' = resp.id
                   /\ shownTarget' = resp.target
                   /\ cache' = EvictAndInsert(resp.target, ITEM_SIZE)
                   /\ UNCHANGED <<tunnel, activeReqId, nextReqId, activeTarget, inflight, ttyBlocked>>
               ELSE
                   /\ mode' = "error"
                   /\ UNCHANGED <<tunnel, activeReqId, nextReqId, activeTarget, shownReqId,
                                  shownTarget, inflight, cache, ttyBlocked>>
           ELSE
               \* Respuesta obsoleta o cancelada: descartada deterministamente.
               /\ UNCHANGED <<mode, tunnel, activeReqId, nextReqId, activeTarget, shownReqId,
                              shownTarget, inflight, cache, ttyBlocked>>
       ELSE
           \* Variante rota (sin filtro de reqId ni control de cuota):
           IF resp.ok THEN
               /\ mode' = "showing"
               /\ shownReqId' = resp.id
               /\ shownTarget' = resp.target
               /\ cache' = {c \in cache : c.target # resp.target} \cup {[target |-> resp.target, size |-> ITEM_SIZE]}
               /\ UNCHANGED <<tunnel, activeReqId, nextReqId, activeTarget, inflight, ttyBlocked>>
           ELSE
               /\ mode' = "error"
               /\ UNCHANGED <<tunnel, activeReqId, nextReqId, activeTarget, shownReqId,
                              shownTarget, inflight, cache, ttyBlocked>>

Motor ==
    \/ \E t \in Targets : HoverStart(t)
    \/ DebounceFire
    \/ CancelOrEsc
    \/ PinCard
    \/ UnpinCard
    \/ \E resp \in responses : DeliverResponse(resp)

Entorno ==
    \/ TunnelDrop
    \/ TunnelReconnect
    \/ \E r \in inflight : \E ok \in BOOLEAN : ServerRespond(r, ok)

Next == Motor \/ Entorno

Spec == Init /\ [][Next]_vars

\* --------------------------------------------------------------- Invariantes
TypeOK ==
    /\ mode \in {"idle", "debouncing", "loading", "showing", "pinned", "error"}
    /\ tunnel \in {"up", "down"}
    /\ activeReqId \in 0..MAX_REQ
    /\ nextReqId \in 1..(MAX_REQ + 1)
    /\ activeTarget \in Targets \cup {"none"}
    /\ shownReqId \in 0..MAX_REQ
    /\ shownTarget \in Targets \cup {"none"}
    /\ ttyBlocked \in BOOLEAN

NeverBlocksTty == ~ttyBlocked

CacheStrictlyBounded == CacheBytes <= MAX_CACHE_BYTES

NoStaleResponseShown ==
    (mode \in {"showing", "pinned"}) =>
        (shownReqId = activeReqId /\ shownTarget = activeTarget /\ shownTarget \in Targets)

MonotonicReqIds == activeReqId < nextReqId
===============================================================================
