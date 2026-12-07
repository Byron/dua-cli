# dua-core

`dua-core` traverses filesystems in parallel using a work-stealing thread pool. It reports paths, file types, and optional metadata for tools such as [dua-cli](https://crates.io/crates/dua-cli).

## Quick start

Add the library to your project with `cargo add dua-core`. This example uses four workers to list paths under the current directory and prints filesystem errors to standard error.

```rust
use std::path::Path;

use dua_core::{Options, Order, walk};

fn main() {
    for result in walk(
        Path::new("."),
        4,
        Order::ParentFirst,
        Options::default().skip_metadata(),
        |_| true,
    ) {
        match result {
            Ok(entry) => println!("{}", entry.path().display()),
            Err(error) => eprintln!("{error}"),
        }
    }
}
```

## Traversal options

- Use `walk` for a single root and an iterator over entries and filesystem errors.
- Use `MultiWalk` to traverse multiple roots and receive batches and per-root completion events from a shared pool.
- Use `Order::ParentFirst` when each parent must arrive before its descendants. `Order::Completion` allows batches to arrive as work finishes. Sibling order is unspecified in either mode.

Both APIs treat symbolic links as leaf entries. Returning `false` from the descent predicate keeps the directory entry and skips its descendants.

For metadata options, streaming roots, and cancellation, see the [API documentation](https://docs.rs/dua-core).
