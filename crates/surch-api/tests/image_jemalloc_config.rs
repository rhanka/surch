#![cfg(target_os = "linux")]

use tikv_jemalloc_ctl::raw;

#[global_allocator]
static GLOBAL: tikv_jemallocator::Jemalloc = tikv_jemallocator::Jemalloc;

#[test]
#[ignore = "CI supplies the allocator environment from the runtime Dockerfile"]
fn runtime_image_jemalloc_settings() {
    // SAFETY: These are the documented mallctl types (ssize_t, ssize_t, bool).
    let (dirty_decay_ms, muzzy_decay_ms, background_thread) = unsafe {
        (
            raw::read::<libc::ssize_t>(b"arenas.dirty_decay_ms\0").unwrap(),
            raw::read::<libc::ssize_t>(b"arenas.muzzy_decay_ms\0").unwrap(),
            raw::read::<bool>(b"background_thread\0").unwrap(),
        )
    };
    println!(
        "arenas.dirty_decay_ms={dirty_decay_ms}, arenas.muzzy_decay_ms={muzzy_decay_ms}, background_thread={background_thread}"
    );
    assert_eq!(
        (dirty_decay_ms, muzzy_decay_ms, background_thread),
        (0, 0, true)
    );
}
