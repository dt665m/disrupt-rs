-------------------------------- MODULE MPMC --------------------------------
(* Successful, finite multi-producer runs. A reservation owns a sequence
   range. It does not necessarily grant access to the underlying slots. *)

EXTENDS Integers, Sequences

CONSTANTS Writers, Readers, MaxPublished, Size, NULL

ASSUME /\ Size \in Nat \ {0}
       /\ MaxPublished \in Nat
       /\ Readers # {} /\ Writers # {} /\ Readers \intersect Writers = {}

VARIABLES
  ringbuffer,
  next_sequence,    \* First unreserved sequence. Can run ahead of the ring.
  claim,            \* Each writer's range and the next slot to update.
  published,        \* Absolute inclusive end at each batch or suffix head.
  read,             \* Last released sequence per reader.
  consumed,         \* Observed payloads, including any current read.
  pc

vars == << ringbuffer, next_sequence, claim, published, read, consumed, pc >>

Buffer == INSTANCE RingBuffer

Reserve == "Reserve"
Access  == "Access"
Advance == "Advance"

Transition(t, from, to) ==
  /\ pc[t] = from
  /\ pc' = [pc EXCEPT ![t] = to]

Idle == [first |-> -1, slot |-> -1, last |-> -1]

ClearOfReaders(last) ==
  \A r \in Readers : last - Size <= read[r]

(***************************************************************************)
(* Writers                                                                 *)
(***************************************************************************)

(* A blocking single takes a ticket immediately. A batch succeeds at CAS
   only if its entire range fits. A successful nonblocking single is also
   covered by the single path when capacity is available. Failed attempts
   have no effect on the ring and are represented by stuttering. *)
ReserveRange(w) ==
  /\ Transition(w, Reserve, Access)
  /\ \E n \in 1..Size :
       LET first == next_sequence
           last  == first + n - 1
       IN /\ last < MaxPublished
          /\ n = 1 \/ ClearOfReaders(last)
          /\ next_sequence' = last + 1
          /\ claim' = [claim EXCEPT ![w] =
               [first |-> first, slot |-> first, last |-> last]]
  /\ UNCHANGED << ringbuffer, published, read, consumed >>

BeginWrite(w) ==
  LET c == claim[w]
  IN /\ Transition(w, Access, Advance)
     \* A batch was already cleared. A ticket waits for its own slot,
     \* never for the moving tail of later reservations.
     /\ c.first # c.last \/ ClearOfReaders(c.first)
     /\ Buffer!Write(Buffer!IndexOf(c.slot), w, c.slot)
     /\ UNCHANGED << next_sequence, claim, published, read, consumed >>

EndWrite(w) ==
  LET c == claim[w]
      finished == c.slot = c.last
  IN /\ Transition(w, Advance, IF finished THEN Reserve ELSE Access)
     /\ Buffer!EndWrite(Buffer!IndexOf(c.slot), w)
     /\ IF finished
           THEN /\ published' = [published EXCEPT ![Buffer!IndexOf(c.first)] = c.last]
                /\ claim' = [claim EXCEPT ![w] = Idle]
           ELSE /\ UNCHANGED published
                /\ claim' = [claim EXCEPT ![w].slot = @ + 1]
     /\ UNCHANGED << next_sequence, read, consumed >>

(***************************************************************************)
(* Readers                                                                 *)
(***************************************************************************)

(* One-event polls exercise partial batches. A marker from an earlier lap
   cannot cover next. Forward the suffix before releasing its old head. *)
BeginRead(r) ==
  LET next  == read[r] + 1
      index == Buffer!IndexOf(next)
      last  == published[index]
  IN /\ Transition(r, Access, Advance)
     /\ next <= last /\ last < next + Size
     /\ Buffer!BeginRead(index, r)
     /\ consumed' = [consumed EXCEPT ![r] = Append(@, Buffer!Read(index))]
     /\ published' = IF next = last THEN published
                     ELSE [published EXCEPT ![Buffer!IndexOf(next + 1)] = last]
     /\ UNCHANGED << next_sequence, claim, read >>

EndRead(r) ==
  LET next == read[r] + 1
  IN /\ Transition(r, Advance, Access)
     /\ Buffer!EndRead(Buffer!IndexOf(next), r)
     /\ read' = [read EXCEPT ![r] = next]
     /\ UNCHANGED << next_sequence, claim, published, consumed >>

(***************************************************************************)
(* Specification                                                           *)
(***************************************************************************)

Init ==
  /\ Buffer!Init
  /\ next_sequence = 0
  /\ claim     = [w \in Writers                |-> Idle]
  /\ published = [i \in 0..Buffer!LastIndex    |-> -1]
  /\ read      = [r \in Readers                |-> -1]
  /\ consumed  = [r \in Readers                |-> << >>]
  /\ pc        = [t \in Writers \union Readers |-> IF t \in Writers THEN Reserve ELSE Access]

WriterStep(w) == ReserveRange(w) \/ BeginWrite(w) \/ EndWrite(w)
ReaderStep(r) == BeginRead(r) \/ EndRead(r)

Drained == \A r \in Readers : read[r] = MaxPublished - 1

Next ==
  \/ \E w \in Writers : WriterStep(w)
  \/ \E r \in Readers : ReaderStep(r)
  \/ Drained /\ UNCHANGED vars

(* Publication is finite. Continuously enabled participants eventually step. *)
Fairness ==
  /\ \A w \in Writers : WF_vars(WriterStep(w))
  /\ \A r \in Readers : WF_vars(ReaderStep(r))

Spec == Init /\ [][Next]_vars /\ Fairness

(***************************************************************************)
(* Checks                                                                  *)
(***************************************************************************)

NoDataRaces == Buffer!NoDataRaces

NoSuffixOverwrite ==
  \A r \in Readers :
    LET q == read[r] + 1
        last == published[Buffer!IndexOf(q)]
    IN q < last /\ last < q + Size => published[Buffer!IndexOf(q + 1)] <= last

TypeOk ==
  /\ Buffer!TypeOk
  /\ next_sequence \in 0..MaxPublished
  /\ claim \in [Writers -> [first: Int, slot: Int, last: Int]]
  /\ published \in [0..Buffer!LastIndex -> Int]
  /\ read \in [Readers -> Int]
  /\ consumed \in [Readers -> Seq(Nat)]
  /\ pc \in [Writers \union Readers -> {Reserve, Access, Advance}]

(* Protect unread data even when a reader has not started to borrow it. *)
NoEarlyReuse ==
  \A i \in 0..Buffer!LastIndex :
    ringbuffer.slots[i] # NULL => ClearOfReaders(ringbuffer.slots[i])

InOrder ==
  \A r \in Readers : consumed[r] = [i \in 1..Len(consumed[r]) |-> i - 1]

Liveliness ==
  <>[] (Drained /\ \A r \in Readers : consumed[r] = [i \in 1..MaxPublished |-> i - 1])

=============================================================================
