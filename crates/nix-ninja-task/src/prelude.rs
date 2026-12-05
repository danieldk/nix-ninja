//! Setup script for the command of a task.
//!
//! A build can ask for a script that runs in the shell of the task right
//! before the command, by setting `NIX_NINJA_TASK_PRELUDE` to the path of a
//! script. The script is sourced, so the variables that it exports are visible
//! to the command. This is for settings that must be computed when the task runs.

/// Environment variable with the path of the script.
pub const TASK_PRELUDE_VAR: &str = "NIX_NINJA_TASK_PRELUDE";

/// Returns the shell command to run for a task: the command line, preceded by
/// sourcing the prelude when there is one.
pub fn command_with_prelude(cmdline: &str, has_prelude: bool) -> String {
    if has_prelude {
        format!(". \"${TASK_PRELUDE_VAR}\" || exit 1\n{cmdline}")
    } else {
        cmdline.to_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    fn run(command: &str, prelude_body: Option<&str>) -> (i32, String) {
        let dir = std::env::temp_dir().join(format!(
            "nn-prelude-test-{}-{}",
            std::process::id(),
            prelude_body.map_or(0, |b| b.len())
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let script = dir.join("prelude.sh");
        let mut cmd = Command::new("/bin/sh");
        if let Some(body) = prelude_body {
            std::fs::write(&script, body).unwrap();
            cmd.env(TASK_PRELUDE_VAR, &script);
        }
        let out = cmd.args(["-c", command]).output().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        (
            out.status.code().unwrap_or(-1),
            String::from_utf8_lossy(&out.stdout).trim().to_owned(),
        )
    }

    #[test]
    fn command_is_unchanged_without_a_prelude() {
        assert_eq!(command_with_prelude("gcc -c a.c", false), "gcc -c a.c");
    }

    #[test]
    fn prelude_is_sourced_before_the_command() {
        let command = command_with_prelude("echo $THREADS", true);
        let (code, out) = run(&command, Some("export THREADS=7\n"));
        assert_eq!((code, out.as_str()), (0, "7"));
    }

    #[test]
    fn prelude_can_compute_from_the_environment() {
        let command = command_with_prelude("echo \"--threads=$t\"", true);
        let body = "t=12\nif [ \"${NIX_BUILD_CORES:-0}\" -gt 0 ] && [ \"$NIX_BUILD_CORES\" -lt \"$t\" ]; then t=$NIX_BUILD_CORES; fi\nexport t\n";
        let dir = std::env::temp_dir().join(format!("nn-prelude-env-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let script = dir.join("p.sh");
        std::fs::write(&script, body).unwrap();
        for (cores, expected) in [
            ("64", "--threads=12"),
            ("4", "--threads=4"),
            ("0", "--threads=12"),
        ] {
            let out = Command::new("/bin/sh")
                .args(["-c", &command])
                .env(TASK_PRELUDE_VAR, &script)
                .env("NIX_BUILD_CORES", cores)
                .output()
                .unwrap();
            assert_eq!(
                String::from_utf8_lossy(&out.stdout).trim(),
                expected,
                "cores={cores}"
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn command_exit_status_is_kept() {
        let command = command_with_prelude("exit 3", true);
        assert_eq!(run(&command, Some(":\n")).0, 3);
    }

    #[test]
    fn failing_prelude_fails_the_task() {
        let command = command_with_prelude("echo ran", true);
        let (code, out) = run(&command, Some("false\n"));
        assert_eq!(code, 1);
        assert_eq!(out, "");
    }
}
