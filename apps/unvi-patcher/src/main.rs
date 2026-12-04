use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use unvi_core::{
    AbiStatus, ImplementationState, ModuleClass, SymbolId, classify_module, find_binding,
};
use unvi_pe::{
    DescriptorRedirect, ImageInfo, ImportSymbol, PeMetadata, SymbolRedirect, metadata, parse,
    patch_imports, unpatch_imports,
};

#[derive(Debug)]
struct BuildProfile {
    id: &'static str,
    sha256: &'static str,
    approved: bool,
    note: &'static str,
}

static BUILD_PROFILES: [BuildProfile; 2] = [
    BuildProfile {
        id: "gta6-lite-assets-2026-11-27-candidate",
        sha256: "259585CD6F647216950033BB8F1BA501690E4ABBAD8BBC81747D5A53D38C5509",
        approved: false,
        note: "Filename is game_scarlett_master.exe; user requested GameScarlet.exe",
    },
    BuildProfile {
        id: "gta6-xbox-mydump-reference",
        sha256: "E95020B2FA4A721DB3DF59FDECF75621730AC559D8835252F6C3B658D5A08993",
        approved: false,
        note: "Local dump reference; requested build and Xbox ABI still unverified",
    },
];

#[derive(Debug)]
struct ModuleReport {
    name: String,
    class: ModuleClass,
    present_beside_exe: Option<bool>,
    symbols: Vec<SymbolReport>,
}

#[derive(Debug)]
struct SymbolReport {
    name: String,
    iat_rva: u32,
    state: &'static str,
    alias: Option<&'static str>,
}

#[derive(Debug)]
struct AnalysisReport {
    path: PathBuf,
    sha256: [u8; 32],
    info: ImageInfo,
    metadata: PeMetadata,
    profile: Option<&'static BuildProfile>,
    modules: Vec<ModuleReport>,
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("unvi-patcher: {error}");
            ExitCode::from(2)
        }
    }
}

fn run() -> Result<(), String> {
    let mut args = std::env::args().skip(1);
    let command = args.next().ok_or_else(usage)?;
    let input = args.next().map(PathBuf::from).ok_or_else(usage)?;

    match command.as_str() {
        "analyze" | "plan" => {
            let mut json_output = None;
            while let Some(argument) = args.next() {
                if argument == "--json" {
                    json_output = Some(PathBuf::from(
                        args.next().ok_or("--json requires an output path")?,
                    ));
                } else {
                    return Err(format!("unknown argument: {argument}\n{}", usage()));
                }
            }
            let bytes = read_image(&input)?;
            let report = analyze(&input, &bytes)?;
            print_report(&report, command == "plan");
            if let Some(path) = json_output {
                write_json_report(&report, &path)?;
                println!("JSON report: {}", path.display());
            }
            Ok(())
        }
        "patch" => {
            let mut output = None;
            let mut provisional = false;
            while let Some(argument) = args.next() {
                if argument == "--output" {
                    output = Some(PathBuf::from(
                        args.next().ok_or("--output requires a path")?,
                    ));
                } else if argument == "--provisional" {
                    provisional = true;
                } else {
                    return Err(format!("unknown argument: {argument}\n{}", usage()));
                }
            }
            let output = output.ok_or("patch requires --output <copy.exe>")?;
            patch_file(&input, &output, provisional)
        }
        "unpatch" => {
            let mut output = None;
            while let Some(argument) = args.next() {
                if argument == "--output" {
                    output = Some(PathBuf::from(
                        args.next().ok_or("--output requires a path")?,
                    ));
                } else {
                    return Err(format!("unknown argument: {argument}\n{}", usage()));
                }
            }
            let output = output.ok_or("unpatch requires --output <original-copy.exe>")?;
            unpatch_file(&input, &output)
        }
        _ => Err(usage()),
    }
}

fn usage() -> String {
    "usage:\n  unvi-patcher analyze <exe> [--json <report.json>]\n  unvi-patcher plan <exe> [--json <plan.json>]\n  unvi-patcher patch <exe> --output <patched-copy.exe> [--provisional]\n  unvi-patcher unpatch <patched.exe> --output <restored-copy.exe>".into()
}

fn read_image(path: &Path) -> Result<Vec<u8>, String> {
    fs::read(path).map_err(|error| format!("cannot read {}: {error}", path.display()))
}

fn analyze(path: &Path, bytes: &[u8]) -> Result<AnalysisReport, String> {
    let sha256 = sha256(bytes)?;
    let info = parse(bytes).map_err(|error| error.to_string())?;
    let metadata = metadata(bytes).map_err(|error| error.to_string())?;
    let profile = profile_for(&sha256);
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let modules = info
        .imports
        .iter()
        .map(|module| {
            let class = classify_module(&module.dll);
            let present_beside_exe = match class {
                ModuleClass::WindowsNative => None,
                ModuleClass::NativeRuntime => {
                    let system = std::env::var("windir").unwrap_or_else(|_| "C:\\Windows".into());
                    Some(
                        parent.join(&module.dll).is_file()
                            || Path::new(&system)
                                .join("System32")
                                .join(&module.dll)
                                .is_file(),
                    )
                }
                _ => Some(parent.join(&module.dll).is_file()),
            };
            let symbols = module
                .entries
                .iter()
                .map(|entry| {
                    let (name, id) = match &entry.symbol {
                        ImportSymbol::Name { name, .. } => {
                            (name.clone(), SymbolId::Name(name.clone()))
                        }
                        ImportSymbol::Ordinal(ordinal) => {
                            (format!("#{ordinal}"), SymbolId::Ordinal(*ordinal))
                        }
                    };
                    let binding = find_binding(&module.dll, &id);
                    let (state, alias) = match binding {
                        Some(binding) if binding.redirectable() => {
                            ("redirectable", Some(binding.alias))
                        }
                        Some(binding)
                            if binding.abi == AbiStatus::CandidateVerified
                                && binding.state == ImplementationState::Implemented =>
                        {
                            ("implemented_candidate_abi_verified", Some(binding.alias))
                        }
                        Some(binding)
                            if binding.abi == AbiStatus::CandidateVerified
                                && binding.state == ImplementationState::Stubbed =>
                        {
                            ("stubbed_candidate_abi_verified", Some(binding.alias))
                        }
                        Some(binding)
                            if binding.abi == AbiStatus::CandidateVerified
                                && binding.state == ImplementationState::WrapperOnly =>
                        {
                            ("wrapper_only_candidate_abi_verified", Some(binding.alias))
                        }
                        Some(binding)
                            if binding.state == ImplementationState::Stubbed
                                && binding.abi == AbiStatus::Provisional =>
                        {
                            ("stubbed_abi_provisional", Some(binding.alias))
                        }
                        Some(binding)
                            if binding.state == ImplementationState::Implemented
                                && binding.abi == AbiStatus::Provisional =>
                        {
                            ("implemented_abi_provisional", Some(binding.alias))
                        }
                        Some(binding)
                            if binding.state == ImplementationState::WrapperOnly
                                && binding.abi == AbiStatus::Provisional =>
                        {
                            ("wrapper_only_abi_provisional", Some(binding.alias))
                        }
                        Some(_) => ("implementation_pending", None),
                        None if matches!(
                            class,
                            ModuleClass::WindowsNative | ModuleClass::NativeRuntime
                        ) =>
                        {
                            ("native_passthrough", None)
                        }
                        None if class == ModuleClass::GameProvided
                            && present_beside_exe == Some(true) =>
                        {
                            ("game_module_available", None)
                        }
                        None if class == ModuleClass::XboxRuntime => ("xbox_runtime_pending", None),
                        None if present_beside_exe == Some(true) => {
                            ("external_module_available", None)
                        }
                        None if present_beside_exe == Some(false) => {
                            ("external_module_missing", None)
                        }
                        None => ("unknown", None),
                    };
                    SymbolReport {
                        name,
                        iat_rva: entry.iat_slot_rva,
                        state,
                        alias,
                    }
                })
                .collect();
            ModuleReport {
                name: module.dll.clone(),
                class,
                present_beside_exe,
                symbols,
            }
        })
        .collect();
    Ok(AnalysisReport {
        path: path.to_path_buf(),
        sha256,
        info,
        metadata,
        profile,
        modules,
    })
}

fn profile_for(hash: &[u8; 32]) -> Option<&'static BuildProfile> {
    let fingerprint = hex(hash);
    BUILD_PROFILES
        .iter()
        .find(|profile| fingerprint.eq_ignore_ascii_case(profile.sha256))
}

fn print_report(report: &AnalysisReport, show_plan: bool) {
    let info = &report.info;
    println!("file                 : {}", report.path.display());
    println!("sha256               : {}", hex(&report.sha256));
    println!("machine              : 0x{:04X}", info.machine);
    println!("timestamp            : 0x{:08X}", info.timestamp);
    println!(
        "subsystem            : {} ({})",
        info.subsystem,
        info.subsystem_name()
    );
    println!("image base           : 0x{:016X}", info.image_base);
    println!("entry RVA            : 0x{:08X}", info.entry_rva);
    println!("SizeOfImage          : 0x{:08X}", info.size_of_image);
    println!("sections             : {}", info.sections.len());
    println!(
        "normal imports       : {} symbols / {} descriptors",
        info.import_count(),
        info.imports.len()
    );
    println!(
        "delay imports        : {} symbols / {} descriptors",
        info.delay_imports
            .iter()
            .map(|module| module.entries.len())
            .sum::<usize>(),
        info.delay_imports.len()
    );
    println!("exports              : {}", info.exports.len());
    println!(
        "TLS callbacks        : {}",
        info.tls.as_ref().map_or(0, |tls| tls.callback_rvas.len())
    );
    println!("base relocations     : {}", info.has_relocations);
    println!("exception table      : {}", info.has_exception_table);
    println!("load config          : {}", info.has_load_config);
    println!(
        "CFG enabled          : {}",
        report.metadata.dll_characteristics & 0x4000 != 0
    );
    println!(
        "security directory   : {}",
        report.metadata.security_directory.any_nonzero()
    );
    println!(
        "bound import directory: {}",
        report.metadata.bound_import_directory.present()
    );
    println!(
        "IAT directory        : {}",
        report.metadata.iat_directory.present()
    );
    if let Some(profile) = report.profile {
        println!(
            "profile              : {} (approved: {})",
            profile.id, profile.approved
        );
        println!("profile note         : {}", profile.note);
    } else {
        println!("profile              : unrecognized fingerprint");
    }

    println!("\nImport module inventory:");
    for module in &report.modules {
        let present = match module.present_beside_exe {
            Some(true) => "present",
            Some(false) => "missing",
            None => "system/API-set",
        };
        let counts = count_states(&module.symbols);
        println!(
            "  {:<36} {:<14} {:<12} {:>3} symbols  redirectable={} candidate-abi={} pending={}",
            module.name,
            format!("{:?}", module.class),
            present,
            module.symbols.len(),
            counts.0,
            counts.2,
            counts.1,
        );
        if show_plan && module.class == ModuleClass::XboxRuntime {
            for symbol in &module.symbols {
                println!(
                    "      {:<48} {:<32} alias={:<44} IAT={:#010x}",
                    symbol.name,
                    symbol.state,
                    symbol.alias.unwrap_or("-"),
                    symbol.iat_rva
                );
            }
        }
    }
    let total = report
        .modules
        .iter()
        .map(|module| module.symbols.len())
        .sum::<usize>();
    let redirectable = report
        .modules
        .iter()
        .flat_map(|module| &module.symbols)
        .filter(|symbol| symbol.state == "redirectable")
        .count();
    let pending = report
        .modules
        .iter()
        .flat_map(|module| &module.symbols)
        .filter(|symbol| {
            symbol.state.contains("pending")
                || symbol.state.contains("provisional")
                || symbol.state.contains("missing")
                || symbol.state == "unknown"
        })
        .count();
    let candidate_verified = report
        .modules
        .iter()
        .flat_map(|module| &module.symbols)
        .filter(|symbol| symbol.state.contains("candidate_abi_verified"))
        .count();
    println!(
        "\nplan summary         : {redirectable}/{total} imports approved for redirection; {candidate_verified} candidate ABI confirmed; {pending} pending/unknown"
    );
}

fn count_states(symbols: &[SymbolReport]) -> (usize, usize, usize) {
    let redirectable = symbols
        .iter()
        .filter(|symbol| symbol.state == "redirectable")
        .count();
    let pending = symbols
        .iter()
        .filter(|symbol| {
            symbol.state.contains("pending")
                || symbol.state.contains("provisional")
                || symbol.state.contains("missing")
                || symbol.state == "unknown"
        })
        .count();
    let candidate_verified = symbols
        .iter()
        .filter(|symbol| symbol.state.contains("candidate_abi_verified"))
        .count();
    (redirectable, pending, candidate_verified)
}

fn write_json_report(report: &AnalysisReport, output: &Path) -> Result<(), String> {
    if let Some(parent) = output
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        fs::create_dir_all(parent).map_err(|error| {
            format!(
                "cannot create report directory {}: {error}",
                parent.display()
            )
        })?;
    }
    let mut json = String::new();
    json.push_str("{\n");
    json.push_str(&format!(
        "  \"path\": {},\n",
        json_string(&report.path.display().to_string())
    ));
    json.push_str(&format!(
        "  \"sha256\": {},\n",
        json_string(&hex(&report.sha256))
    ));
    json.push_str(&format!(
        "  \"machine\": {},\n",
        json_string(&format!("0x{:04X}", report.info.machine))
    ));
    json.push_str(&format!("  \"timestamp\": {},\n", report.info.timestamp));
    json.push_str(&format!(
        "  \"image_base\": {},\n",
        json_string(&format!("0x{:016X}", report.info.image_base))
    ));
    json.push_str(&format!(
        "  \"size_of_image\": {},\n",
        report.info.size_of_image
    ));
    json.push_str(&format!(
        "  \"normal_import_count\": {},\n",
        report.info.import_count()
    ));
    json.push_str(&format!(
        "  \"normal_descriptor_count\": {},\n",
        report.info.imports.len()
    ));
    json.push_str(&format!(
        "  \"delay_import_count\": {},\n",
        report
            .info
            .delay_imports
            .iter()
            .map(|module| module.entries.len())
            .sum::<usize>()
    ));
    json.push_str(&format!("  \"has_tls\": {},\n", report.info.tls.is_some()));
    json.push_str(&format!(
        "  \"has_relocations\": {},\n",
        report.info.has_relocations
    ));
    json.push_str(&format!(
        "  \"has_exception_table\": {},\n",
        report.info.has_exception_table
    ));
    json.push_str(&format!(
        "  \"has_load_config\": {},\n",
        report.info.has_load_config
    ));
    json.push_str(&format!(
        "  \"cfg_enabled\": {},\n",
        report.metadata.dll_characteristics & 0x4000 != 0
    ));
    json.push_str(&format!(
        "  \"has_authenticode_directory\": {},\n",
        report.metadata.security_directory.any_nonzero()
    ));
    if let Some(profile) = report.profile {
        json.push_str(&format!("  \"profile\": {},\n", json_string(profile.id)));
        json.push_str(&format!("  \"profile_approved\": {},\n", profile.approved));
    } else {
        json.push_str("  \"profile\": null,\n  \"profile_approved\": false,\n");
    }
    json.push_str("  \"modules\": [\n");
    for (module_index, module) in report.modules.iter().enumerate() {
        json.push_str("    {\n");
        json.push_str(&format!("      \"name\": {},\n", json_string(&module.name)));
        json.push_str(&format!(
            "      \"class\": {},\n",
            json_string(&format!("{:?}", module.class))
        ));
        match module.present_beside_exe {
            Some(present) => json.push_str(&format!("      \"present_beside_exe\": {present},\n")),
            None => json.push_str("      \"present_beside_exe\": null,\n"),
        }
        json.push_str("      \"symbols\": [\n");
        for (symbol_index, symbol) in module.symbols.iter().enumerate() {
            json.push_str("        {");
            json.push_str(&format!(
                "\"name\": {}, \"iat_rva\": {}, \"state\": {}",
                json_string(&symbol.name),
                json_string(&format!("0x{:08X}", symbol.iat_rva)),
                json_string(symbol.state)
            ));
            if let Some(alias) = symbol.alias {
                json.push_str(&format!(", \"alias\": {}", json_string(alias)));
            }
            json.push('}');
            if symbol_index + 1 != module.symbols.len() {
                json.push(',');
            }
            json.push('\n');
        }
        json.push_str("      ]\n    }");
        if module_index + 1 != report.modules.len() {
            json.push(',');
        }
        json.push('\n');
    }
    json.push_str("  ]\n}\n");
    fs::write(output, json).map_err(|error| format!("cannot write {}: {error}", output.display()))
}

fn json_string(value: &str) -> String {
    let mut output = String::from("\"");
    for character in value.chars() {
        match character {
            '"' => output.push_str("\\\""),
            '\\' => output.push_str("\\\\"),
            '\n' => output.push_str("\\n"),
            '\r' => output.push_str("\\r"),
            '\t' => output.push_str("\\t"),
            character if character.is_control() => {
                output.push_str(&format!("\\u{:04x}", character as u32))
            }
            character => output.push(character),
        }
    }
    output.push('"');
    output
}

/// `provisional` permits unverified aliases, except known incompatible bindings.
fn patch_file(input: &Path, output: &Path, provisional: bool) -> Result<(), String> {
    let bytes = read_image(input)?;
    let report = analyze(input, &bytes)?;
    if provisional {
        eprintln!("unvi-patcher: --provisional redirects unverified ABIs; for development only");
    } else {
        let profile = report
            .profile
            .ok_or("patch refused: executable fingerprint is not in a known profile")?;
        if !profile.approved {
            return Err(format!(
                "patch refused: profile {} is a candidate and is not approved ({})",
                profile.id, profile.note
            ));
        }
    }
    let redirects = build_redirects(&report.info, provisional);
    if redirects.is_empty() {
        return Err(
            "patch refused: no exports have both verified ABI and implemented behavior".into(),
        );
    }
    validate_required_modules(&report.modules, &redirects)?;
    let patched =
        patch_imports(&bytes, &redirects, report.sha256).map_err(|error| error.to_string())?;
    write_new_file(output, &patched.bytes)?;
    println!(
        "patched copy written: {} ({} descriptors, {} symbols; IAT RVAs preserved)",
        output.display(),
        patched.report.redirected_descriptors,
        patched.report.redirected_symbols
    );
    Ok(())
}

fn validate_required_modules(
    modules: &[ModuleReport],
    redirects: &[DescriptorRedirect],
) -> Result<(), String> {
    let missing: Vec<_> = modules
        .iter()
        .enumerate()
        .filter(|(index, module)| {
            module.present_beside_exe == Some(false)
                && !matches!(
                    module.class,
                    ModuleClass::WindowsNative | ModuleClass::NativeRuntime
                )
                && !redirects
                    .iter()
                    .any(|redirect| redirect.descriptor_index == *index)
        })
        .map(|(_, module)| module.name.as_str())
        .collect();
    if !missing.is_empty() {
        return Err(format!(
            "patch refused: unresolved import modules remain: {}",
            missing.join(", ")
        ));
    }
    Ok(())
}

fn build_redirects(info: &ImageInfo, provisional: bool) -> Vec<DescriptorRedirect> {
    let mut redirects = Vec::new();
    for (descriptor_index, module) in info.imports.iter().enumerate() {
        let mut symbols = Vec::with_capacity(module.entries.len());
        let mut complete = true;
        for entry in &module.entries {
            let id = match &entry.symbol {
                ImportSymbol::Name { name, .. } => SymbolId::Name(name.clone()),
                ImportSymbol::Ordinal(ordinal) => SymbolId::Ordinal(*ordinal),
            };
            let Some(binding) = find_binding(&module.dll, &id) else {
                complete = false;
                break;
            };
            if !binding.redirectable() && !provisional {
                complete = false;
                break;
            }
            symbols.push(SymbolRedirect {
                source: entry.symbol.clone(),
                alias: binding.alias.to_owned(),
            });
        }
        if complete && !symbols.is_empty() {
            redirects.push(DescriptorRedirect {
                descriptor_index,
                source_module: module.dll.clone(),
                target_module: "unvi.dll".into(),
                symbols,
            });
        }
    }
    redirects
}

fn unpatch_file(input: &Path, output: &Path) -> Result<(), String> {
    let bytes = fs::read(input).map_err(|error| format!("cannot read input: {error}"))?;
    let result = unpatch_imports(&bytes).map_err(|error| error.to_string())?;
    let actual_hash = sha256(&result.bytes)?;
    if actual_hash != result.original_sha256 {
        return Err(format!(
            "unpatch verification failed: restored SHA-256 {} does not match recorded {}",
            hex(&actual_hash),
            hex(&result.original_sha256)
        ));
    }
    write_new_file(output, &result.bytes)?;
    println!(
        "restored copy written: {} (SHA-256 verified)",
        output.display()
    );
    Ok(())
}

fn write_new_file(path: &Path, bytes: &[u8]) -> Result<(), String> {
    if path.exists() {
        return Err(format!(
            "output already exists; refusing to overwrite {}",
            path.display()
        ));
    }
    if let Some(parent) = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        fs::create_dir_all(parent).map_err(|error| {
            format!(
                "cannot create output directory {}: {error}",
                parent.display()
            )
        })?;
    }
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or("output path has no valid filename")?;
    let temporary = path.with_file_name(format!("{file_name}.unvi-tmp"));
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&temporary)
        .map_err(|error| {
            format!(
                "cannot create temporary output {}: {error}",
                temporary.display()
            )
        })?;
    if let Err(error) = file.write_all(bytes).and_then(|_| file.sync_all()) {
        let _ = fs::remove_file(&temporary);
        return Err(format!("cannot write temporary output: {error}"));
    }
    drop(file);
    if let Err(error) = fs::rename(&temporary, path) {
        let _ = fs::remove_file(&temporary);
        return Err(format!("cannot publish output {}: {error}", path.display()));
    }
    Ok(())
}

fn hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789ABCDEF";
    let mut output = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        output.push(DIGITS[(byte >> 4) as usize] as char);
        output.push(DIGITS[(byte & 0x0F) as usize] as char);
    }
    output
}

#[cfg(windows)]
fn sha256(bytes: &[u8]) -> Result<[u8; 32], String> {
    type CryptoHandle = usize;
    const PROV_RSA_AES: u32 = 24;
    const CRYPT_VERIFYCONTEXT: u32 = 0xF000_0000;
    const CALG_SHA_256: u32 = 0x0000_800C;
    const HP_HASHVAL: u32 = 0x0002;

    #[link(name = "advapi32")]
    unsafe extern "system" {
        fn CryptAcquireContextW(
            provider: *mut CryptoHandle,
            container: *const u16,
            provider_name: *const u16,
            provider_type: u32,
            flags: u32,
        ) -> i32;
        fn CryptCreateHash(
            provider: CryptoHandle,
            algorithm: u32,
            key: CryptoHandle,
            flags: u32,
            hash: *mut CryptoHandle,
        ) -> i32;
        fn CryptHashData(hash: CryptoHandle, data: *const u8, length: u32, flags: u32) -> i32;
        fn CryptGetHashParam(
            hash: CryptoHandle,
            parameter: u32,
            data: *mut u8,
            length: *mut u32,
            flags: u32,
        ) -> i32;
        fn CryptDestroyHash(hash: CryptoHandle) -> i32;
        fn CryptReleaseContext(provider: CryptoHandle, flags: u32) -> i32;
    }

    let mut provider = 0;
    // SAFETY: CryptoAPI initializes the provider handle through the output pointer.
    if unsafe {
        CryptAcquireContextW(
            &mut provider,
            std::ptr::null(),
            std::ptr::null(),
            PROV_RSA_AES,
            CRYPT_VERIFYCONTEXT,
        )
    } == 0
    {
        return Err(format!(
            "CryptAcquireContextW failed: {}",
            std::io::Error::last_os_error()
        ));
    }

    let mut hash = 0;
    // SAFETY: provider is a valid handle returned by CryptAcquireContextW.
    if unsafe { CryptCreateHash(provider, CALG_SHA_256, 0, 0, &mut hash) } == 0 {
        // SAFETY: release the provider acquired above.
        unsafe { CryptReleaseContext(provider, 0) };
        return Err(format!(
            "CryptCreateHash failed: {}",
            std::io::Error::last_os_error()
        ));
    }

    let mut failure = None;
    for chunk in bytes.chunks(1024 * 1024) {
        // SAFETY: chunk points to readable bytes for the supplied length.
        if unsafe { CryptHashData(hash, chunk.as_ptr(), chunk.len() as u32, 0) } == 0 {
            failure = Some(format!(
                "CryptHashData failed: {}",
                std::io::Error::last_os_error()
            ));
            break;
        }
    }

    let mut digest = [0u8; 32];
    let mut digest_length = digest.len() as u32;
    if failure.is_none()
        // SAFETY: digest is a writable 32-byte buffer and digest_length describes it.
        && unsafe { CryptGetHashParam(hash, HP_HASHVAL, digest.as_mut_ptr(), &mut digest_length, 0) } == 0
    {
        failure = Some(format!(
            "CryptGetHashParam failed: {}",
            std::io::Error::last_os_error()
        ));
    }
    // SAFETY: release both handles created above.
    unsafe {
        CryptDestroyHash(hash);
        CryptReleaseContext(provider, 0);
    }
    if let Some(error) = failure {
        return Err(error);
    }
    if digest_length != 32 {
        return Err(format!(
            "CryptoAPI returned unexpected SHA-256 length {digest_length}"
        ));
    }
    Ok(digest)
}

#[cfg(not(windows))]
fn sha256(_bytes: &[u8]) -> Result<[u8; 32], String> {
    Err("SHA-256 provider is currently implemented for Windows targets".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dump_reference_profile_is_unapproved_and_requires_an_exact_fingerprint() {
        let mut hash = [
            0xe9, 0x50, 0x20, 0xb2, 0xfa, 0x4a, 0x72, 0x1d, 0xb3, 0xdf, 0x59, 0xfd, 0xec, 0xf7,
            0x56, 0x21, 0x73, 0x0a, 0xc5, 0x59, 0xd8, 0x83, 0x52, 0x52, 0xf6, 0xc3, 0xb6, 0x58,
            0xd5, 0xa0, 0x89, 0x93,
        ];
        let profile = profile_for(&hash).expect("reference dump fingerprint");
        assert_eq!(profile.id, "gta6-xbox-mydump-reference");
        assert!(!profile.approved);

        hash[31] ^= 1;
        assert!(profile_for(&hash).is_none());
    }

    #[test]
    fn only_unredirected_descriptors_require_the_original_module() {
        let absent_xmem = || ModuleReport {
            name: "xmem.dll".into(),
            class: ModuleClass::XboxRuntime,
            present_beside_exe: Some(false),
            symbols: Vec::new(),
        };
        let modules = [absent_xmem(), absent_xmem()];
        let redirects = [DescriptorRedirect {
            descriptor_index: 0,
            source_module: "xmem.dll".into(),
            target_module: "unvi.dll".into(),
            symbols: vec![SymbolRedirect {
                source: ImportSymbol::Name {
                    name: "XMemAlloc".into(),
                    hint: 0,
                },
                alias: "__unvi_xmem_XMemAlloc".into(),
            }],
        }];

        validate_required_modules(&modules[..1], &redirects).unwrap();
        let error = validate_required_modules(&modules, &redirects).unwrap_err();
        assert_eq!(
            error,
            "patch refused: unresolved import modules remain: xmem.dll"
        );
    }

    #[test]
    fn only_provisional_mode_redirects_the_candidate_dstorage_factory() {
        use unvi_pe::{ImportEntry, ImportModule};
        let info = ImageInfo {
            machine: 0x8664,
            characteristics: 0,
            timestamp: 0,
            subsystem: 0,
            dll_characteristics: 0,
            image_base: 0,
            size_of_image: 0,
            entry_rva: 0,
            stack_reserve: 0,
            stack_commit: 0,
            sections: Vec::new(),
            imports: vec![ImportModule {
                dll: "XCRDAPI.dll".into(),
                entries: vec![ImportEntry {
                    symbol: ImportSymbol::Name {
                        hint: 0,
                        name: "DStorageGetFactory".into(),
                    },
                    iat_slot_rva: 0,
                }],
            }],
            delay_imports: Vec::new(),
            exports: Vec::new(),
            tls: None,
            has_relocations: false,
            has_exception_table: false,
            has_load_config: false,
            codeview: None,
        };
        assert!(build_redirects(&info, false).is_empty());
        let redirects = build_redirects(&info, true);
        assert_eq!(redirects.len(), 1);
        assert_eq!(
            redirects[0].symbols[0].alias,
            "__unvi_dstorage_DStorageGetFactory"
        );
    }
}
