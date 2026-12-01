---------------------------- MODULE KittyGraphics ----------------------------
(* Maquina de estados formal de la tienda GPU de Kitty Graphics Protocol
   (crates/cosmic-kitty-core) en cosmic-term.
   Verifica memoria GPU estrictamente acotada, ausencia de colocaciones colgantes
   (dangling placements) al borrar o evictar imagenes, y limite duro de fragmentos
   pendientes ante transmisiones chunked (m=1/m=0) o malformadas. *)
EXTENDS Naturals, FiniteSets

CONSTANTS ImageIds, PlaceIds, ITEM_SIZE, MAX_STORE_BYTES, MAX_IMAGE_BYTES, CHECK_GUARDS

VARIABLES
    images,         \* conjunto de [id, size]
    placements,     \* conjunto de [pid, imageId]
    pendingId,      \* id en transmision chunked o 0
    pendingBytes    \* bytes acumulados del fragmento actual

vars == <<images, placements, pendingId, pendingBytes>>

RECURSIVE SumImgBytes(_)
SumImgBytes(S) ==
    IF S = {} THEN 0
    ELSE LET x == CHOOSE e \in S : TRUE
         IN x.size + SumImgBytes(S \ {x})

StoredIds == {img.id : img \in images}
StoreBytes == SumImgBytes(images)

Init ==
    /\ images = {}
    /\ placements = {}
    /\ pendingId = 0
    /\ pendingBytes = 0

\* Inicio o continuacion de carga por fragmentos (m=1).
TransmitChunk(id, chunkBytes) ==
    /\ id \in ImageIds
    /\ chunkBytes \in 1..MAX_IMAGE_BYTES
    /\ IF pendingId = 0 \/ pendingId = id THEN
           IF CHECK_GUARDS /\ (pendingBytes + chunkBytes > MAX_IMAGE_BYTES) THEN
               \* Excede presupuesto: abortar transmision limpia sin corromper la tienda.
               /\ pendingId' = 0
               /\ pendingBytes' = 0
               /\ UNCHANGED <<images, placements>>
           ELSE
               /\ pendingId' = id
               /\ pendingBytes' = pendingBytes + chunkBytes
               /\ UNCHANGED <<images, placements>>
       ELSE
           \* Nueva transmision invalida la anterior incompleta.
           /\ pendingId' = id
           /\ pendingBytes' = chunkBytes
           /\ UNCHANGED <<images, placements>>

\* Cierre y commit de imagen en tienda GPU (m=0).
CommitImage(id) ==
    /\ id \in ImageIds
    /\ LET sz == ITEM_SIZE
           withoutSame == {img \in images : img.id # id}
       IN IF CHECK_GUARDS THEN
              IF sz > MAX_STORE_BYTES THEN
                  /\ pendingId' = 0
                  /\ pendingBytes' = 0
                  /\ UNCHANGED <<images, placements>>
              ELSE IF SumImgBytes(withoutSame) + sz <= MAX_STORE_BYTES THEN
                  /\ images' = withoutSame \cup {[id |-> id, size |-> sz]}
                  /\ pendingId' = 0
                  /\ pendingBytes' = 0
                  /\ UNCHANGED placements
              ELSE
                  \* Eviccion acotada + limpieza atomica de placements huerfanos.
                  /\ images' = {[id |-> id, size |-> sz]}
                  /\ placements' = {p \in placements : p.imageId = id}
                  /\ pendingId' = 0
                  /\ pendingBytes' = 0
          ELSE
              \* Variante rota: inserta sin evictar y sin limpiar placements.
              /\ images' = withoutSame \cup {[id |-> id, size |-> sz]}
              /\ pendingId' = 0
              /\ pendingBytes' = 0
              /\ UNCHANGED placements

\* Colocacion (a=p / a=T) de una imagen ya presente en la tienda.
PlaceImage(pid, id) ==
    /\ pid \in PlaceIds
    /\ id \in ImageIds
    /\ IF CHECK_GUARDS THEN
           /\ id \in StoredIds
           /\ placements' = {p \in placements : p.pid # pid} \cup {[pid |-> pid, imageId |-> id]}
       ELSE
           /\ placements' = {p \in placements : p.pid # pid} \cup {[pid |-> pid, imageId |-> id]}
    /\ UNCHANGED <<images, pendingId, pendingBytes>>

\* Borrado de imagen por ID (a=d, d=I, i=id).
DeleteImage(id) ==
    /\ id \in StoredIds
    /\ images' = {img \in images : img.id # id}
    /\ IF CHECK_GUARDS THEN
           placements' = {p \in placements : p.imageId # id}
       ELSE
           UNCHANGED placements
    /\ UNCHANGED <<pendingId, pendingBytes>>

\* Borrado total de pantalla/tienda (a=d, d=a o d=A).
DeleteAll ==
    /\ images' = {}
    /\ placements' = {}
    /\ pendingId' = 0
    /\ pendingBytes' = 0

Next ==
    \/ \E id \in ImageIds : \E c \in 1..2 : TransmitChunk(id, c)
    \/ \E id \in ImageIds : CommitImage(id)
    \/ \E pid \in PlaceIds : \E id \in ImageIds : PlaceImage(pid, id)
    \/ \E id \in ImageIds : DeleteImage(id)
    \/ DeleteAll

Spec == Init /\ [][Next]_vars

\* --------------------------------------------------------------- Invariantes
TypeOK ==
    /\ pendingId \in ImageIds \cup {0}
    /\ pendingBytes \in Nat

GpuMemoryStrictlyBounded == StoreBytes <= MAX_STORE_BYTES

NoDanglingPlacements == \A p \in placements : p.imageId \in StoredIds

PendingChunkBounded == pendingBytes <= MAX_IMAGE_BYTES
===============================================================================
