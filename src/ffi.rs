// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (c) 2026 Faiz

use std::ffi::CStr;
use std::os::raw::c_char;
use std::sync::atomic::{AtomicBool, Ordering};
use tracing::{error, warn};

static RUNNING: AtomicBool = AtomicBool::new(false);

/// # Safety
/// `config_path_ptr` must be null or a valid null-terminated utf-8 string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn dvp_start(config_path_ptr: *const c_char) -> i32 {
    if RUNNING.swap(true, Ordering::SeqCst) {
        warn!("dvp engine is already running in this process");
        return 1;
    }

    let config_path = if config_path_ptr.is_null() {
        "config.toml"
    } else {
        match unsafe { CStr::from_ptr(config_path_ptr) }.to_str() {
            Ok(s) => s,
            Err(_) => {
                RUNNING.store(false, Ordering::SeqCst);
                return -1;
            }
        }
    };

    let path_str = config_path.to_string();

    std::thread::spawn(move || {
        let runtime = match tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
        {
            Ok(rt) => rt,
            Err(e) => {
                eprintln!("failed to build tokio runtime: {e}");
                RUNNING.store(false, Ordering::SeqCst);
                return;
            }
        };

        runtime.block_on(async move {
            if let Err(e) = crate::run_engine(&path_str).await {
                error!("dvp engine execution failed: {e}");
            }
        });

        RUNNING.store(false, Ordering::SeqCst);
    });

    0
}
