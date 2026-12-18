//! The local repository ships Python sources for this VM's own operator ABI.
//! It contains no CPython binaries. The installed files, including metadata,
//! are ordinary workspace files. Importing a package executes its initializer.
use super::*;

const VERSION: &str = "0.1.0+wagent.1";
struct Release {
    name: &'static str,
    source: &'static [u8],
    dependencies: &'static [&'static str],
}
const RELEASES: &[Release] = &[
    Release {
        name: "numpy",
        source: include_bytes!("numpy.py"),
        dependencies: &[],
    },
    Release {
        name: "pandas",
        source: include_bytes!("pandas.py"),
        dependencies: &["numpy"],
    },
];

fn release(name: &str) -> Option<&'static Release> {
    RELEASES
        .iter()
        .find(|r| normalized(name).eq(r.name.bytes()))
}

pub(super) fn resolve(
    requirement: &str,
    no_deps: bool,
    cancelled: &dyn Fn() -> bool,
) -> R<(BTreeMap<String, Vec<u8>>, String)> {
    let (name, pin) = requirement
        .split_once("==")
        .unwrap_or((requirement, VERSION));
    let root = release(name).filter(|_| pin == VERSION).ok_or(NO_MATCH)?;
    let mut pending = vec![root];
    let mut selected = BTreeSet::new();
    let mut files = BTreeMap::new();
    let mut message = String::new();
    while let Some(package) = pending.pop() {
        if cancelled() {
            return Err("KeyboardInterrupt".into());
        }
        let name = package.name;
        if !selected.insert(name) {
            continue;
        }
        let mut metadata = format!(
            "Metadata-Version: 2.1\nName: {name}\nVersion: {VERSION}\nSummary: Native workspace Python subset\n"
        );
        for &dep in package.dependencies {
            metadata += &format!("Requires-Dist: {dep}=={VERSION}\n");
            if !no_deps {
                pending.push(release(dep).ok_or(NO_MATCH)?);
            }
        }
        let info = format!("{name}-{VERSION}.dist-info");
        let mut members = BTreeMap::from([
            (format!("{name}/__init__.py"), package.source.to_vec()),
            (format!("{info}/METADATA"), metadata.into_bytes()),
            (
                format!("{info}/WHEEL"),
                b"Wheel-Version: 1.0\nRoot-Is-Purelib: true\nTag: py3-none-wagent\n".to_vec(),
            ),
        ]);
        record(&mut members, &info, name == root.name)?;
        for (path, data) in members {
            if files.insert(path, data).is_some() {
                return Err("ValueError: package path conflict".into());
            }
        }
        if !message.is_empty() {
            message.push(' ');
        }
        message += &format!("{name}-{VERSION}");
    }
    Ok((files, message))
}
