# memslab-seal

A program that must answer in time allocates when it starts, and never again. This crate checks that. A thread seals itself, and from then on an allocation there ends the process, or is counted.

```rust
use memslab_seal::{OnAllocation, Sealable, exempt, seal};

#[global_allocator]
static ALLOCATOR: Sealable = Sealable::system();

fn main() -> Result<(), Box<dyn std::error::Error>> {
  // Everything that the thread will ever need.
  let mut numbers = Vec::with_capacity(1000);

  let seal = seal(OnAllocation::Count)?;
  numbers.extend(0..1000);
  assert_eq!(seal.count(), 0);

  // This one has to grow.
  numbers.push(1000);
  assert_eq!(seal.count(), 1);

  // A call that cannot do without, such as a TLS handshake.
  exempt(|| numbers.reserve(5000));
  assert_eq!(seal.count(), 1);
  Ok(())
}
```

- **A seal belongs to one thread.** The others allocate as they like.
- **`OnAllocation::Abort`** says how many bytes were asked for, and ends the process there. So a debugger, or the core that it leaves, shows who has asked.
- **What allocates at its first use has to be used once before the seal,** a lock on macOS for example, such as that of the standard error output.
- **A free is no allocation.** A reallocation is one, also if it makes a block smaller.
- **A panic may allocate,** or nobody would read its message.
- **What it cannot see:** C code that calls `malloc` by itself. And memory that the program maps by itself is not an allocation either.

It costs one test of a thread's own variable for each allocation. It has no dependencies.

## License

Licensed under either of [Apache License, Version 2.0](LICENSE-APACHE) or [MIT license](LICENSE-MIT) at your option.
