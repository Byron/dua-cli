# dua-core

`dua-core` is a library for parallel filesystem traversal backed by a work-stealing worker pool.

# [`Walk`] or [`MultiWalk`]

Use [`walk`] to iterate over a single root. Its [`Walk`] yields one entry or filesystem error
at a time, starting with the root. [`Walk::next_cancellable`] checks a cancellation flag between
entries and while waiting for worker output. On cancellation it discards buffered entries and
joins the workers after their in-flight filesystem calls finish. A deletion tool can combine
this with [`Options::skip_metadata`] to collect only paths and file types before removing anything.
[`Walk::restart`] can reuse the workers after an exhausted directory walk.

Use [`MultiWalk::prepare`] to receive whole batches or track multiple roots. Start with
[paths](MultiWalkBuilder::start_paths), [prepared entries](MultiWalkBuilder::start_entries), or
[streamed roots](MultiWalkBuilder::stream_roots). [`MultiWalk::recv`] reports a root index
and a [`RootEvent`] for each batch, root completion, or terminal worker failure. With an optional
[batch visitor](MultiWalkBuilder::visit_batches), workers pass their batches directly to the
visitor and `recv` reports completions and worker failures. Fixed root entries are visited on
the calling thread during startup. Use a timed `recv` to check for cancellation between
waits, and drop the walk to stop its workers.

Both APIs use the same worker scheduling. [`Order::ParentFirst`] publishes each entry's batch
before scheduling its children, while [`Order::Completion`] allows descendant batches to arrive
first when their reads finish sooner. Sibling order is unspecified in both modes.

The `descend` predicate prunes a directory's descendants while keeping the directory entry.
Both APIs report symbolic links without following them.

# Scheduling

The root directory starts in a shared injector queue. On platforms where directory-entry
metadata may require another syscall, directory reads enqueue small metadata batches, and
metadata batches enqueue accepted child directories. Windows and macOS walks consume native
metadata returned by directory enumeration instead. Multi-threaded macOS walks probe the
initial bulk refills and distribute metadata lookups when those reads spend time waiting.
[`MultiWalkBuilder::stream_roots`] accepts additional roots while walking on the same worker pool.
Workers check submitted roots before their local queues so existing trees cannot starve new roots.
Every worker can run available jobs from its local queue or steal from a peer. Each
successful thief wakes another idle worker, ramping up only while work remains stealable. A
worker parks when no queue has work and is unparked when new work arrives or the walk stops. The
pool emits its final event once all roots finish and root submissions are closed; dropping
the walk stops and joins all workers.

Linux completion-order metadata walks combine file-only results across directory jobs into
batches of at most 512 entries per worker. Partial batches are published before descent
callbacks or parking. Directory batches, root entries, errors, and parent-first results are
sent directly. Buffered entries keep their root active until they have been published, so
completion cannot overtake them.
