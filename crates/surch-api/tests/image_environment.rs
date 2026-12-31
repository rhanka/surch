const DOCKERFILE: &str = include_str!("../../../Dockerfile");

#[test]
fn runtime_image_enables_disk_id_maps_and_prefixes() {
    let (_, runtime) = DOCKERFILE
        .split_once(" AS runtime\n")
        .expect("runtime stage");
    let env: Vec<_> = runtime
        .lines()
        .find(|line| line.starts_with("ENV "))
        .expect("runtime ENV instruction")
        .split_ascii_whitespace()
        .collect();
    for setting in ["SURCH_IDMAP_DISK=1", "SURCH_PREFIX_DISK=1"] {
        assert!(env.contains(&setting), "missing runtime setting {setting}");
    }
}

#[test]
fn runtime_jemalloc_assignment_remains_extractable_by_ci() {
    // ci.yml expects indentation, a single assignment and the end of the line.
    let assignments: Vec<_> = DOCKERFILE
        .lines()
        .filter(|line| line.starts_with([' ', '\t']))
        .map(|line| line.trim_start_matches([' ', '\t']))
        .filter(|line| {
            line.starts_with("_RJEM_MALLOC_CONF=") && line.split_ascii_whitespace().count() == 1
        })
        .collect();
    assert_eq!(
        assignments,
        ["_RJEM_MALLOC_CONF=background_thread:true,dirty_decay_ms:0,muzzy_decay_ms:0"]
    );
}
