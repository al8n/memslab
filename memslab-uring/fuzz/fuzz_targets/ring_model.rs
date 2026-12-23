//! A ring over the simulated kernel does what the bytes say, and is held against
//! a model after each step (`src/driver/model.rs`). The kernel takes its choices
//! from the same bytes.

#![no_main]

use libfuzzer_sys::fuzz_target;

fuzz_target!(|bytes: &[u8]| memslab_uring::__run_model(bytes));
