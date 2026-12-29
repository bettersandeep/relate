### Changed

- The WebAssembly bundle reserves an 8 MiB link stack instead of 16 MiB, so a fresh instance's linear memory is about 10 MiB instead of 18 MiB. Every wasm stack and limit test passes; the nesting budget, traversal-depth limit and memory backstop are unchanged.
