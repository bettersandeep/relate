#![no_main]

use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    relate_surface_fuzz::packstream_roundtrip(data);
});
