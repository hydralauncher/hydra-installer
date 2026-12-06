//! Compiles the Windows resources (icon, manifest, version information) from
//! the templates in `assets/`, stamped with the package version so the
//! executable's file details always match `Cargo.toml`.
use std::{
    env, fs,
    path::Path,
    time::{SystemTime, UNIX_EPOCH},
};

/// The (UTC) year of a Unix time, by Howard Hinnant's days-to-civil steps.
fn year(seconds: u64) -> u64 {
    let days = seconds / 86_400 + 719_468;
    let era = days / 146_097;
    let day_of_era = days - era * 146_097;
    let year_of_era =
        (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    // Years start in March here, so January and February belong to the next one.
    let after_february = (5 * day_of_year + 2) / 153 >= 10;
    year_of_era + era * 400 + u64::from(after_february)
}

fn main() {
    for file in ["assets/app.rc", "assets/app.manifest", "assets/icon.ico"] {
        println!("cargo:rerun-if-changed={file}");
    }
    println!("cargo:rerun-if-env-changed=SOURCE_DATE_EPOCH");
    let version = env::var("CARGO_PKG_VERSION").expect("package version");
    // The copyright year is the build's, as in the Electron app's setup.
    let built = env::var("SOURCE_DATE_EPOCH")
        .ok()
        .and_then(|s| s.parse().ok())
        .or_else(|| Some(SystemTime::now().duration_since(UNIX_EPOCH).ok()?.as_secs()))
        .expect("build time");
    let copyright_year = year(built).to_string();
    // Windows wants four numbers; a pre-release suffix is left out.
    let numbers: Vec<u16> = version
        .split(['.', '-', '+'])
        .take(3)
        .map(|n| n.parse().expect("numeric major.minor.patch"))
        .collect();
    let [major, minor, patch] = numbers[..] else {
        panic!("version {version} is not major.minor.patch");
    };
    let out = env::var("OUT_DIR").expect("OUT_DIR");
    let assets = Path::new(&env::var("CARGO_MANIFEST_DIR").expect("manifest dir")).join("assets");
    let slashes = |p: &str| p.replace('\\', "/");
    let fill = |text: String| {
        text.replace("@VERSION@", &version)
            .replace("@VERSION_COMMAS@", &format!("{major},{minor},{patch},0"))
            .replace("@VERSION_DOTS@", &format!("{major}.{minor}.{patch}.0"))
            .replace("@YEAR@", &copyright_year)
            .replace("@ASSETS@", &slashes(&assets.to_string_lossy()))
            .replace("@OUT_DIR@", &slashes(&out))
    };
    let read = |name: &str| fs::read_to_string(assets.join(name)).expect(name);
    fs::write(
        Path::new(&out).join("app.manifest"),
        fill(read("app.manifest")),
    )
    .expect("write app.manifest");
    let rc = Path::new(&out).join("app.rc");
    fs::write(&rc, fill(read("app.rc"))).expect("write app.rc");
    embed_resource::compile(&rc, embed_resource::NONE)
        .manifest_required()
        .expect("compile Windows resources");
}
