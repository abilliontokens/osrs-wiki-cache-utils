//! Locates an OpenRune/RSMod-style game-server checkout whose `.data` directory holds local
//! JS5 caches and gameval mappings.

use std::{
    env,
    path::{Path, PathBuf},
};

/// Environment variable naming the server checkout when `--server-root` is absent.
pub(crate) const SERVER_ROOT_ENV: &str = "RSPS_ROOT";

/// Returns the explicit root, else a non-empty `RSPS_ROOT`.
pub(crate) fn resolve(explicit: Option<&Path>) -> Option<PathBuf> {
    explicit.map(Path::to_path_buf).or_else(|| {
        env::var_os(SERVER_ROOT_ENV)
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
    })
}
