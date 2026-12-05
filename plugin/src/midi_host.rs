//! Launch the portable helper that hosts a free-running MIDI VST3 source.
use std::{path::Path, path::PathBuf, process::Child};

pub(crate) fn launch(
    bundle: &Path,
    plugin_name: &str,
    stream_port: u16,
    stream_token: &str,
) -> Result<(Child, PathBuf, PathBuf), String> {
    let helper = helper_path()?;
    if !helper.is_file() {
        return Err(format!(
            "The Rustel MIDI host helper is missing beside the portable package: {}",
            helper.display()
        ));
    }
    validate_plugin_selection(bundle, plugin_name)?;

    let config_path = std::env::temp_dir().join(format!(
        "rustel-midi-host-{}-{stream_port}.json",
        std::process::id()
    ));
    let status_path = config_path.with_extension("status.json");
    let _ = std::fs::remove_file(&status_path);
    let config = serde_json::json!({
        "plugin_path": bundle.to_string_lossy().into_owned(),
        "plugin_name": plugin_name,
        "input_midi_path": "",
        "output_midi_path": "",
        "status_path": status_path.to_string_lossy(),
        "duration_seconds": 0,
        "ticks_per_beat": 480,
        "tempo_microseconds": 500000,
        "stream_host": "127.0.0.1",
        "stream_port": stream_port,
        "stream_token": stream_token,
    });
    let encoded = serde_json::to_vec(&config)
        .map_err(|error| format!("Could not prepare the MIDI host settings: {error}"))?;
    std::fs::write(&config_path, encoded)
        .map_err(|error| format!("Could not write the MIDI host settings: {error}"))?;

    match std::process::Command::new(&helper)
        .arg(&config_path)
        .spawn()
    {
        Ok(child) => Ok((child, config_path, status_path)),
        Err(error) => {
            let _ = std::fs::remove_file(&config_path);
            let _ = std::fs::remove_file(&status_path);
            Err(format!("Could not open the MIDI VST editor: {error}"))
        }
    }
}

fn validate_plugin_selection(bundle: &Path, plugin_name: &str) -> Result<(), String> {
    if !bundle.exists() {
        return Err(format!(
            "The selected MIDI VST3 bundle does not exist: {}",
            bundle.display()
        ));
    }
    if plugin_name.trim().is_empty() {
        return Err("Choose a scanned MIDI VST3 plugin before opening its editor.".into());
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::validate_plugin_selection;
    use std::{fs, path::PathBuf};

    #[test]
    fn accepts_a_scanned_vst3_module_file() {
        let module =
            std::env::temp_dir().join(format!("rustel-midi-module-{}.vst3", std::process::id()));
        fs::write(&module, b"test module").expect("create module file");

        assert!(validate_plugin_selection(&module, "Logo MIDI").is_ok());

        fs::remove_file(module).expect("remove module file");
    }

    #[test]
    fn accepts_a_scanned_vst3_bundle_directory() {
        let bundle =
            std::env::temp_dir().join(format!("rustel-midi-bundle-{}", std::process::id()));
        let _ = fs::remove_dir_all(&bundle);
        fs::create_dir_all(&bundle).expect("create bundle directory");

        assert!(validate_plugin_selection(&bundle, "Logo MIDI").is_ok());

        fs::remove_dir_all(bundle).expect("remove bundle directory");
    }

    #[test]
    fn reports_missing_bundle_and_empty_plugin_name_separately() {
        let missing = PathBuf::from("missing-midi-plugin.vst3");
        let missing_error = validate_plugin_selection(&missing, "Logo MIDI")
            .expect_err("missing bundle should be rejected");
        assert!(missing_error.contains("bundle does not exist"));

        let existing =
            std::env::temp_dir().join(format!("rustel-midi-empty-name-{}", std::process::id()));
        fs::create_dir_all(&existing).expect("create test bundle");
        let empty_name_error = validate_plugin_selection(&existing, " ")
            .expect_err("empty plugin name should be rejected");
        assert!(empty_name_error.contains("Choose a scanned MIDI VST3 plugin"));
        fs::remove_dir_all(existing).expect("remove test bundle");
    }
}

#[cfg(windows)]
fn helper_path() -> Result<PathBuf, String> {
    let module = crate::portable_csound::current_module_file()
        .ok_or_else(|| "Could not locate the loaded Rustel VST3 module.".to_owned())?;
    crate::portable_csound::package_directory_for_module(&module)
        .map(|directory| directory.join("RustelMidiHost.exe"))
        .ok_or_else(|| "Could not locate the Rustel portable package folder.".to_owned())
}

#[cfg(not(windows))]
fn helper_path() -> Result<PathBuf, String> {
    Err("The live MIDI VST editor helper is currently packaged for Windows x64.".into())
}
