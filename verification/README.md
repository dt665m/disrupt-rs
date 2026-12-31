# Checking the ring with TLC

Open the model in the TLA+ Toolbox or run TLC from this directory with a configuration file. Both models use `RingBuffer.tla`. Writer and reader identifiers must be disjoint.

| Model | Writers | Readers | Size | MaxPublished |
|:--|:--|:--|--:|--:|
| `Disruptor.tla` (single producer) | {"w"} | {"r1", "r2"} | 8 | 10 |
| `MPMC.tla` (quick check) | {"w1", "w2"} | {"r1", "r2"} | 4 | 8 |
| `MPMC.tla` (larger search) | {"w1", "w2"} | {"r1", "r2"} | 8 | 10 |

Run the single-producer check with `java -cp /path/to/tla2tools.jar tlc2.TLC -config Disruptor.cfg Disruptor`.
The writer reserves up to one lap using its cached limit. It can abandon one
update after writing any prefix, then retry from the first unpublished sequence.
Readers may advance between slot updates. The checks cover batch visibility,
slot reuse, the cached limit, and delivery of every published event in order.

For the quick multi-producer check, save the following as `MPMC.cfg` and run `java -cp /path/to/tla2tools.jar tlc2.TLC -config MPMC.cfg MPMC`.

```text
SPECIFICATION Spec
CONSTANTS
  Writers = {"w1", "w2"}
  Readers = {"r1", "r2"}
  Size = 4
  MaxPublished = 8
  NULL = NULL
INVARIANT TypeOk NoDataRaces InOrder NoEarlyReuse NoSuffixOverwrite
PROPERTY Liveliness
CHECK_DEADLOCK TRUE
```

The multi-producer model allows single events to reserve ahead of capacity. A writer still waits for the prior use of its own slot to finish. This includes the execution where a single checks space before reserving. A larger batch must fit before its claim succeeds. Readers take one event per step so a partial read must preserve the rest of a published batch.

These bounded models assume weak fairness, sequentially consistent steps and a finite workload. They do not prove Rust memory ordering, worker cancellation, overflow handling or fairness between competing writers.
