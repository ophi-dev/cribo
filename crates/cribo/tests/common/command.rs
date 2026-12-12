use std::{path::Path, process::Command};

/// Start outside the developer's project and user configuration directories.
/// Tests can override the working directory or pass an explicit fixture config.
pub(super) fn isolated_cribo() -> Command {
    let baseline = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/common");
    let mut command = Command::new(env!("CARGO_BIN_EXE_cribo"));
    command
        .current_dir(&baseline)
        .env("XDG_CONFIG_HOME", &baseline)
        .env("XDG_CONFIG_DIRS", &baseline)
        .env("APPDATA", &baseline)
        .env_remove("CRIBO_SOURCEMAP")
        .env_remove("CRIBO_SOURCES_CONTENT");
    command
}
