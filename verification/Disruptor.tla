----------------------------- MODULE Disruptor -----------------------------
(* One producer, independent readers, and batches of up to one lap.
   A failed update may leave data in slots, but cannot advance publication.
   Allow one interruption anywhere so a finite run still makes progress. *)

EXTENDS Integers, FiniteSets, Sequences

CONSTANTS Writers, Readers, MaxPublished, Size, NULL

ASSUME /\ Cardinality(Writers) = 1 /\ Readers # {}
       /\ Writers \intersect Readers = {}
       /\ Size \in Nat \ {0} /\ MaxPublished \in Nat

VARIABLES
  ringbuffer,
  next,           \* Consumers may read sequences strictly below next.
  limit,          \* Cached exclusive reuse bound.
  batch,          \* First sequence, current slot and exclusive end of the update.
  interrupted,
  read,           \* Last released sequence per reader.
  consumed,       \* Includes the event a reader still holds.
  pc

vars == << ringbuffer, next, limit, batch, interrupted, read, consumed, pc >>

Buffer == INSTANCE RingBuffer
Writer == CHOOSE w \in Writers : TRUE
Idle == [first |-> -1, slot |-> -1, stop |-> -1]
Reserve == "Reserve"
Access  == "Access"
Advance == "Advance"

Transition(t, from, to) ==
  /\ pc[t] = from
  /\ pc' = [pc EXCEPT ![t] = to]

(***************************************************************************)
(* Producer                                                                *)
(***************************************************************************)

Slowest == CHOOSE v \in {read[r] : r \in Readers} : \A r \in Readers : v <= read[r]

(* A failed immediate attempt, an empty batch, or a wait without progress
   leaves the model unchanged. Refresh the bound only on a cache miss. *)
BeginBatch ==
  /\ Transition(Writer, Reserve, Access)
  /\ \E n \in 1..Size :
       LET stop == next + n
       IN /\ stop <= MaxPublished
          /\ limit' = IF stop <= limit THEN limit ELSE Slowest + 1 + Size
          /\ stop <= limit'
          /\ batch' = [first |-> next, slot |-> next, stop |-> stop]
  /\ UNCHANGED << ringbuffer, next, interrupted, read, consumed >>

BeginWrite ==
  /\ Transition(Writer, Access, Advance)
  /\ Buffer!Write(Buffer!IndexOf(batch.slot), Writer, batch.slot)
  /\ UNCHANGED << next, limit, batch, interrupted, read, consumed >>

EndWrite ==
  LET done == batch.slot + 1 = batch.stop
  IN /\ Transition(Writer, Advance, IF done THEN Reserve ELSE Access)
     /\ Buffer!EndWrite(Buffer!IndexOf(batch.slot), Writer)
     /\ batch' = IF done THEN Idle ELSE [batch EXCEPT !.slot = @ + 1]
     /\ next' = IF done THEN batch.stop ELSE next
     /\ UNCHANGED << limit, interrupted, read, consumed >>

CancelUpdate ==
  /\ ~interrupted
  /\ Transition(Writer, Advance, Reserve)
  /\ Buffer!EndWrite(Buffer!IndexOf(batch.slot), Writer)
  /\ interrupted' = TRUE
  /\ batch' = Idle
  /\ UNCHANGED << next, limit, read, consumed >>

(***************************************************************************)
(* Readers                                                                 *)
(***************************************************************************)

BeginRead(r) ==
  LET sequence == read[r] + 1
      index == Buffer!IndexOf(sequence)
  IN /\ sequence < next
     /\ Transition(r, Access, Advance)
     /\ Buffer!BeginRead(index, r)
     /\ consumed' = [consumed EXCEPT ![r] = Append(@, Buffer!Read(index))]
     /\ UNCHANGED << next, limit, batch, interrupted, read >>

EndRead(r) ==
  /\ Transition(r, Advance, Access)
  /\ Buffer!EndRead(Buffer!IndexOf(read[r] + 1), r)
  /\ read' = [read EXCEPT ![r] = @ + 1]
  /\ UNCHANGED << next, limit, batch, interrupted, consumed >>

(***************************************************************************)
(* Specification                                                           *)
(***************************************************************************)

Init ==
  /\ Buffer!Init
  /\ next = 0 /\ limit = Size
  /\ batch = Idle /\ interrupted = FALSE
  /\ read = [r \in Readers |-> -1]
  /\ consumed = [r \in Readers |-> << >>]
  /\ pc = [t \in Writers \union Readers |-> IF t = Writer THEN Reserve ELSE Access]

WriterStep == BeginBatch \/ BeginWrite \/ EndWrite \/ CancelUpdate
ReaderStep(r) == BeginRead(r) \/ EndRead(r)
Drained == \A r \in Readers : read[r] = MaxPublished - 1

Next ==
  \/ WriterStep
  \/ \E r \in Readers : ReaderStep(r)
  \/ Drained /\ UNCHANGED vars

Spec ==
  /\ Init /\ [][Next]_vars
  /\ WF_vars(WriterStep)
  /\ \A r \in Readers : WF_vars(ReaderStep(r))

(***************************************************************************)
(* Checks                                                                  *)
(***************************************************************************)

TypeOk ==
  /\ Buffer!TypeOk
  /\ next \in 0..MaxPublished /\ limit \in next..(MaxPublished + Size)
  /\ IF pc[Writer] = Reserve THEN batch = Idle
     ELSE /\ batch.first \in 0..batch.slot
          /\ batch.slot < batch.stop
          /\ batch.stop <= limit /\ batch.stop <= MaxPublished
  /\ interrupted \in BOOLEAN
  /\ read \in [Readers -> (-1)..(next - 1)]
  /\ consumed \in [Readers -> Seq(Nat)]
  /\ pc \in [Writers \union Readers -> {Reserve, Access, Advance}]

NoDataRaces == Buffer!NoDataRaces

(* Even the completed prefix is private until the last update returns. *)
AtomicBatch == batch = Idle \/ next = batch.first

(* A cached grant must still be valid even if a different reader is slowest. *)
ValidLimit == \A r \in Readers : limit <= read[r] + 1 + Size

NoEarlyReuse ==
  \A i \in 0..Buffer!LastIndex :
    ringbuffer.slots[i] # NULL => \A r \in Readers : ringbuffer.slots[i] - Size <= read[r]

InOrder ==
  \A r \in Readers :
    /\ Len(consumed[r]) <= next
    /\ Len(consumed[r]) = read[r] + 1 + (IF pc[r] = Advance THEN 1 ELSE 0)
    /\ consumed[r] = [i \in 1..Len(consumed[r]) |-> i - 1]

Liveliness ==
  <>[] (Drained /\ \A r \in Readers : consumed[r] = [i \in 1..MaxPublished |-> i - 1])

=============================================================================
