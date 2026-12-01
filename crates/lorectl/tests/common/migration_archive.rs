use std::{fs, path::Path};

pub(super) fn write_archive(dir: &Path) -> std::io::Result<()> {
    fs::write(
        dir.join("lore.db"),
        include_bytes!("../fixtures/migration/v1-archive.db"),
    )
}
