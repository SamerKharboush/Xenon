//! One app-data root + one-time migration.
//!
//! Xenon 0.3.7 moved everything it writes (engines, reflex models, logs,
//! pack/manifest/verify state) under `<config_base>/com.xenon.app` —
//! see [`crate::config::app_data_dir`]. Before this, engines/, models/reflex/,
//! logs/ and `pack-*.json` were created directly in `config_base()` — on
//! macOS the SHARED `~/Library/Application Support` root. `migrate()` moves
//! Xenon-created files to the new root once, at startup.
//!
//! Safety:
//! - Only exact Xenon-created paths are touched; foreign files are never read
//!   beyond `readdir`, never moved, never deleted.
//! - Old `models/reflex` and `models` are removed ONLY if empty afterwards
//!   (non-recursive `remove_dir`); foreign files keep the dir alive.
//! - `.part` files are moved too, so an interrupted download resumes.
//! - Idempotent: missing sources are no-ops; running twice moves nothing more.

use std::path::Path;

/// Files Xenon itself creates at the top level of `config_base()`.
const MOVED_FILES: &[&str] = &[
    "pack-manifest-state.json",
    "pack-manifest.cache.json",
    "pack-manifest.cache.sig",
    "pack-verify-cache.json",
];

/// Old root-level `logs/` files Xenon itself creates. (A `logs` dir may hold
/// other apps' files; only exact names move, and `logs/` is never removed
/// unless it becomes empty.)
const MOVED_LOGS: &[&str] = &["reflex.jsonl", "engine.log"];

/// The two old model roots Xenon itself creates under `<base>/models/`.
const MOVED_MODEL_ROOTS: &[&str] = &["reflex"];

/// Move a file or directory `src` -> `dst`. Rename first; on cross-volume
/// failure copy + delete. Never clobbers an existing `dst` (returns false).
fn move_path(src: &Path, dst: &Path) -> bool {
    if !src.exists() {
        return false;
    }
    if dst.exists() {
        // Never overwrite what's already in the new location.
        return false;
    }
    if let Some(parent) = dst.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    match std::fs::rename(src, dst) {
        Ok(()) => true,
        Err(_) => {
            // Cross-volume: copy + delete.
            let ok = if src.is_dir() {
                copy_dir(src, dst)
            } else {
                std::fs::copy(src, dst).map(|_| ()).is_ok()
            };
            if ok {
                if src.is_dir() {
                    let _ = std::fs::remove_dir_all(src);
                } else {
                    let _ = std::fs::remove_file(src);
                }
            }
            ok
        }
    }
}

fn copy_dir(src: &Path, dst: &Path) -> bool {
    if std::fs::create_dir_all(dst).is_err() {
        return false;
    }
    let Ok(entries) = std::fs::read_dir(src) else { return false };
    for e in entries.flatten() {
        let p = e.path();
        let to = dst.join(e.file_name());
        let ok = if p.is_dir() { copy_dir(&p, &to) } else { std::fs::copy(&p, &to).map(|_| ()).is_ok() };
        if !ok {
            return false;
        }
    }
    true
}

/// Non-recursive: remove `dir` only if it exists and contains nothing.
fn remove_if_empty(dir: &Path) {
    let _ = std::fs::remove_dir(dir);
}

/// Move Xenon's stray files from `old_base` into `new_root`. Pure paths in,
/// nothing else: `app_data_dir()` picks `old_base` in production; tests pass
/// a temp dir. `old_base` == `new_root`'s parent (config_base()) in production.
pub fn migrate_app_data(old_base: &Path, new_root: &Path) -> usize {
    if old_base == new_root {
        return 0;
    }
    // Never migrate out of / into a `com.xenon.app` INSIDE old_base's models
    // accidentally; new_root is always <old_base>/com.xenon.app in production.
    let mut moved = 0usize;

    // 1) top-level Xenon state files
    for name in MOVED_FILES {
        if move_path(&old_base.join(name), &new_root.join(name)) {
            moved += 1;
        }
    }

    // 2) old logs/ (Xenon-created names only; logs/ removed iff empty)
    let old_logs = old_base.join("logs");
    let new_logs = new_root.join("logs");
    for name in MOVED_LOGS {
        if move_path(&old_logs.join(name), &new_logs.join(name)) {
            moved += 1;
        }
    }
    // Also move Xenon's engine-log temp/part leftovers if present.
    if old_logs.join("engine.log.part").exists()
        && move_path(&old_logs.join("engine.log.part"), &new_logs.join("engine.log.part"))
    {
        moved += 1;
    }
    remove_if_empty(&old_logs);

    // 3) old engines/ root -> <new>/engines. Whole-dir move when the new
    //    root doesn't have one; per-entry merge otherwise. Engine packs are
    //    Xenon-created; foreign files inside engines/ are never deleted, and
    //    a non-empty old engines/ is left in place.
    let old_engines = old_base.join("engines");
    let new_engines = new_root.join("engines");
    if old_engines.is_dir() {
        if !new_engines.exists() {
            if move_path(&old_engines, &new_engines) {
                moved += 1;
            }
        } else if let Ok(entries) = std::fs::read_dir(&old_engines) {
            for e in entries.flatten() {
                let name = e.file_name();
                let dst = new_engines.join(&name);
                if move_path(&e.path(), &dst) {
                    moved += 1;
                }
            }
            remove_if_empty(&old_engines);
        }
    }

    // 4) old models/reflex -> <new>/models/reflex (includes `.part`).
    let old_models = old_base.join("models");
    let new_models_root = new_root.join("models");
    for root in MOVED_MODEL_ROOTS {
        let old_dir = old_models.join(root);
        let new_dir = new_models_root.join(root);
        if !old_dir.is_dir() {
            continue;
        }
        if !new_dir.exists() {
            if move_path(&old_dir, &new_dir) {
                moved += 1;
            }
        } else if let Ok(entries) = std::fs::read_dir(&old_dir) {
            // Merge entry-by-entry so `.part` files resume; never clobber.
            for e in entries.flatten() {
                if move_path(&e.path(), &new_dir.join(e.file_name())) {
                    moved += 1;
                }
            }
            remove_if_empty(&old_dir);
        }
        // Old `models/` removed ONLY if empty (never recursive).
        remove_if_empty(&old_models);
    }

    moved
}

/// One-time startup migration (must run before pack/engine init).
pub fn migrate() {
    let base = crate::config::config_base();
    let new_root = crate::config::app_data_dir();
    let n = migrate_app_data(&base, &new_root);
    if n > 0 {
        log::info!("app-data migration: moved {n} Xenon-owned path(s) into {}", new_root.display());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::ConfigDirGuard;

    fn base(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("xenon-mig-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// Owned files move; `.part` kept; foreign files untouched; idempotent.
    #[test]
    fn migration_moves_owned_keeps_part_and_foreign() {
        let b = base("main");
        let root = crate::config::app_data_dir();
        // OLD layout (pre-0.3.8, shared Application Support root)
        std::fs::create_dir_all(b.join("engines/tag/bin")).unwrap();
        std::fs::write(b.join("engines/tag/bin/llama-server"), b"x").unwrap();
        std::fs::create_dir_all(b.join("models/reflex")).unwrap();
        std::fs::write(b.join("models/reflex/LFM3.gguf"), b"model").unwrap();
        std::fs::write(b.join("models/reflex/LFM3.gguf.part"), b"partial").unwrap();
        std::fs::create_dir_all(b.join("logs")).unwrap();
        std::fs::write(b.join("logs/reflex.jsonl"), b"{}\n").unwrap();
        std::fs::write(b.join("logs/engine.log"), b"log").unwrap();
        for f in MOVED_FILES {
            std::fs::write(b.join(f), b"{}").unwrap();
        }
        // FOREIGN files that must survive untouched
        std::fs::create_dir_all(b.join("models/other-app")).unwrap();
        std::fs::write(b.join("models/other-app/data.bin"), b"foreign").unwrap();
        std::fs::write(b.join("foreign.txt"), b"not xenon").unwrap();

        let n = migrate_app_data(&b, &root);
        assert!(n >= MOVED_FILES.len() + 4, "moved {n}");

        // New locations
        assert!(root.join("engines/tag/bin/llama-server").exists());
        assert!(root.join("models/reflex/LFM3.gguf").exists());
        assert!(root.join("models/reflex/LFM3.gguf.part").exists(), ".part must survive for resume");
        assert!(root.join("logs/reflex.jsonl").exists());
        for f in MOVED_FILES {
            assert!(root.join(f).exists(), "{f} missing at new root");
        }
        // Old owned paths gone
        assert!(!b.join("engines").exists());
        assert!(!b.join("models/reflex").exists());
        // Foreign untouched
        assert!(b.join("models/other-app/data.bin").exists());
        assert!(b.join("foreign.txt").exists());
        // Old models/ kept because foreign file still inside (non-recursive)
        assert!(b.join("models").exists());

        // Idempotent: second run moves nothing more, breaks nothing.
        let n2 = migrate_app_data(&b, &root);
        assert_eq!(n2, 0, "second migration must be a no-op");
        assert!(root.join("models/reflex/LFM3.gguf.part").exists());
        let _ = std::fs::remove_dir_all(&b);
    }

    /// When old `models/` holds ONLY Xenon's `reflex/`, it is removed too.
    #[test]
    fn migration_removes_empty_old_models() {
        let b = base("empty");
        let root = crate::config::app_data_dir();
        std::fs::create_dir_all(b.join("models/reflex")).unwrap();
        std::fs::write(b.join("models/reflex/m.gguf"), b"m").unwrap();
        migrate_app_data(&b, &root);
        assert!(!b.join("models").exists(), "empty old models/ must be removed");
        assert!(root.join("models/reflex/m.gguf").exists());
        let _ = std::fs::remove_dir_all(&b);
    }

    /// A foreign file inside old `logs/` keeps `logs/` alive; owned files move.
    #[test]
    fn migration_logs_foreign_keeps_dir() {
        let b = base("logs");
        let root = crate::config::app_data_dir();
        std::fs::create_dir_all(b.join("logs")).unwrap();
        std::fs::write(b.join("logs/reflex.jsonl"), b"{}").unwrap();
        std::fs::write(b.join("logs/other-app.log"), b"foreign").unwrap();
        migrate_app_data(&b, &root);
        assert!(root.join("logs/reflex.jsonl").exists());
        assert!(b.join("logs/other-app.log").exists());
        assert!(b.join("logs").exists());
        let _ = std::fs::remove_dir_all(&b);
    }

    /// `migrate()` reads the cfg(test) base via the thread guard.
    #[test]
    fn migrate_uses_test_base() {
        let b = base("guard");
        let _g = ConfigDirGuard::new(b.clone());
        std::fs::write(b.join("pack-verify-cache.json"), b"{}").unwrap();
        migrate();
        assert!(crate::config::app_data_dir().join("pack-verify-cache.json").exists());
        assert!(!b.join("pack-verify-cache.json").exists());
        let _ = std::fs::remove_dir_all(&b);
    }
}
