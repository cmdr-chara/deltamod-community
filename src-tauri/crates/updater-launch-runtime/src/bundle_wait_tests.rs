use super::*;

#[test]
fn only_executables_directly_in_the_bundle_count() {
    let executables = Path::new("/Games/Copy/DELTARUNE.app/Contents/MacOS");
    let list = "/usr/sbin/cfprefsd\n/Games/Copy/DELTARUNE.app/Contents/MacOS/Mac_Runner\n";
    assert!(running_from(list, executables));
    assert!(!running_from(
        "/Applications/DELTARUNE.app/Contents/MacOS/Mac_Runner\n",
        executables
    ));
    assert!(!running_from(
        "/Games/Copy/DELTARUNE.app/Contents/MacOS/sub/helper\n",
        executables
    ));
}

#[test]
fn only_open_launches_wait_for_the_bundle() {
    let root = std::env::temp_dir();
    let open = LaunchSpec::new(Platform::Macos, "/usr/bin/open", &root)
        .unwrap()
        .arg("-n")
        .arg("-W")
        .arg("/Games/Copy/DELTARUNE.app");
    assert_eq!(
        opened_bundle(&open),
        Some(PathBuf::from("/Games/Copy/DELTARUNE.app"))
    );
    let direct = LaunchSpec::new(Platform::Linux, "sh", &root).unwrap();
    assert_eq!(opened_bundle(&direct), None);
}
