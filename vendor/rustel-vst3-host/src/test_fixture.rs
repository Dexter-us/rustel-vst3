//! Cargo builds cdylib dependencies with a hash in their filename. The
//! upstream fixture installer expects an un-hashed sibling of the test.
//! This adapter is test-only; no fixture library is shipped with Rustel.
pub fn install(root: &std::path::Path) {
    let executable = std::env::current_exe().expect("test executable");
    let folder = executable.parent().unwrap();
    let prefix = format!("{}rustel_vst3_fixture", std::env::consts::DLL_PREFIX);
    let suffix = std::env::consts::DLL_SUFFIX;
    let expected = folder.join(format!("{prefix}{suffix}"));
    if !expected.is_file() {
        let compiled = std::fs::read_dir(folder)
            .unwrap()
            .filter_map(Result::ok)
            .find(|entry| {
                let name = entry.file_name();
                let name = name.to_string_lossy();
                name.starts_with(&format!("{prefix}-")) && name.ends_with(suffix)
            })
            .expect("Cargo must build the fixture cdylib dependency");
        std::fs::copy(compiled.path(), expected).expect("fixture library beside test");
    }
    rustel_vst3_fixture::install(root);
}
