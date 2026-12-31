use std::collections::HashMap;

const DOCKERFILE: &str = include_str!("../../../Dockerfile");

fn runtime_environment(dockerfile: &str) -> HashMap<String, String> {
    let runtime = dockerfile
        .lines()
        .skip_while(|line| !(line.starts_with("FROM ") && line.trim_end().ends_with(" AS runtime")))
        .skip(1)
        .take_while(|line| !line.starts_with("FROM "));

    let mut env = HashMap::new();
    let mut instruction = String::new();
    for line in runtime {
        if let Some(continued) = line.trim_end().strip_suffix('\\') {
            instruction.push_str(continued);
            continue;
        }
        instruction.push_str(line);
        if let Some(assignments) = instruction.trim_start().strip_prefix("ENV ") {
            for (name, value) in assignments
                .split_ascii_whitespace()
                .filter_map(|assignment| assignment.split_once('='))
            {
                env.insert(name.to_owned(), value.to_owned());
            }
        }
        instruction.clear();
    }
    env
}

#[test]
fn runtime_image_enables_disk_id_maps_and_prefixes() {
    let env = runtime_environment(DOCKERFILE);
    for name in ["SURCH_IDMAP_DISK", "SURCH_PREFIX_DISK"] {
        assert_eq!(env.get(name).map(String::as_str), Some("1"), "{name}");
    }
}

#[test]
fn runtime_environment_uses_the_last_assignment() {
    let env = runtime_environment(
        "FROM base AS runtime\nENV SURCH_IDMAP_DISK=1\nENV SURCH_IDMAP_DISK=0\n",
    );
    assert_eq!(env["SURCH_IDMAP_DISK"], "0");
}

#[test]
fn runtime_environment_joins_continued_instructions() {
    let env = runtime_environment(
        r"FROM base AS runtime
ENV SURCH_IDMAP_DISK=1 \
    SURCH_PREFIX_DISK=1
",
    );
    assert_eq!(env["SURCH_PREFIX_DISK"], "1");
}

#[test]
fn runtime_environment_ignores_later_stages() {
    let env = runtime_environment(
        "FROM base AS runtime\nENV SURCH_IDMAP_DISK=1\nFROM base AS later\nENV SURCH_IDMAP_DISK=0\n",
    );
    assert_eq!(env["SURCH_IDMAP_DISK"], "1");
}

#[test]
fn runtime_jemalloc_assignment_remains_extractable_by_ci() {
    // ci.yml expects indentation, a single assignment and the end of the line.
    let is_sed_space = |ch: char| ch.is_ascii_whitespace() || ch == '\x0b';
    let assignments: Vec<_> = DOCKERFILE
        .split('\n')
        .filter(|line| line.starts_with(is_sed_space))
        .map(|line| line.trim_start_matches(is_sed_space))
        .filter(|assignment| {
            assignment
                .strip_prefix("_RJEM_")
                .unwrap_or(assignment)
                .strip_prefix("MALLOC_CONF=")
                .is_some_and(|value| !value.is_empty() && !value.contains(is_sed_space))
        })
        .collect();
    assert_eq!(
        assignments,
        ["_RJEM_MALLOC_CONF=background_thread:true,dirty_decay_ms:0,muzzy_decay_ms:0"]
    );
}
