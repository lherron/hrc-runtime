//! Run in a private directory in two separate SSH sessions (launch, then check).
#[cfg(not(windows))]
fn main() {}

#[cfg(windows)]
fn main() -> anyhow::Result<()> {
    use hrc_platform::*;
    use std::{
        env, fs,
        io::Write,
        path::Path,
        process::{self, Command},
        thread,
        time::{Duration, Instant},
    };
    let exe = env::current_exe()?;
    let sleep = || thread::sleep(Duration::from_secs(90));
    let wait = |ready: &dyn Fn() -> bool| {
        let deadline = Instant::now() + Duration::from_secs(10);
        while !ready() {
            assert!(Instant::now() < deadline, "condition timed out");
            thread::sleep(Duration::from_millis(20));
        }
    };
    let record = Path::new("hrcpty.pid");
    let socket = Path::new("hrcpty.sock");
    match env::args().nth(1).as_deref() {
        Some("launch") => {
            let mut ready = daemonize(Path::new("host.log"))?;
            write_supervisor(record)?;
            write!(ready, "ready {}", process::id())?;
            drop(ready);
            sleep();
        }
        Some("denied") => {
            let error = daemonize(Path::new("denied.log")).expect_err("unexpected breakaway");
            println!("denied breakaway: {error:#}");
            assert!(format!("{error:#}").contains("os error 5"));
        }
        Some("branch") => {
            let grandchild = Command::new(&exe).arg("sleep").spawn()?;
            fs::write("grandchild", grandchild.id().to_string())?;
            sleep();
            drop(grandchild);
        }
        Some("orphan") => {
            let grandchild = Command::new(&exe).arg("sleep").spawn()?;
            fs::write("orphan", grandchild.id().to_string())?;
            drop(grandchild);
        }
        Some("sleep") => sleep(),
        Some("check") => {
            let original = fs::read_to_string(record)?;
            let pid = original.split_whitespace().next().unwrap().parse::<i64>()?;
            assert!(identified_by_pid(pid, socket));
            println!("detached supervisor {pid} survived SSH exit");
            let (_, image) = original.split_once('\n').unwrap();
            fs::write(record, format!("{pid} 1\n{image}"))?;
            assert!(!terminate_supervisor(pid, socket));
            assert!(alive(pid));
            println!("creation mismatch refused, supervisor alive");
            fs::write(record, original.replace("hrc-pty.exe", "unrelated.exe"))?;
            assert!(!terminate_supervisor(pid, socket));
            assert!(alive(pid));
            println!("executable mismatch refused, supervisor alive");
            fs::write(record, original)?;
            assert!(terminate_supervisor(pid, socket));
            wait(&|| !alive(pid));
            println!("matched supervisor terminated");
            let (mut denied, _job) = spawn_tree(Command::new(&exe).arg("denied"))?;
            assert!(denied.wait()?.success());
            for (mode, file) in [("branch", "grandchild"), ("orphan", "orphan")] {
                let (mut child, job) = spawn_tree(Command::new(&exe).arg(mode))?;
                let pid = i64::from(child.id());
                let read = || fs::read_to_string(file).ok()?.parse::<i64>().ok();
                wait(&|| read().is_some());
                let grandchild = read().unwrap();
                if mode == "orphan" {
                    assert!(child.wait()?.success());
                    assert!(!alive(pid));
                } else {
                    assert!(alive(pid));
                }
                assert!(alive(grandchild));
                let commands = enumerate(Probe::Commands)?;
                let grandchild_command =
                    String::from_utf8(enumerate(Probe::Command(grandchild))?.stdout)?;
                assert!(grandchild_command.ends_with(" sleep"));
                assert!(
                    String::from_utf8_lossy(&commands.stdout)
                        .lines()
                        .any(|line| line == grandchild_command)
                );
                println!("enumerated {grandchild_command}");
                println!(
                    "{mode} parent {pid} alive={} grandchild {grandchild} alive=true",
                    alive(pid)
                );
                drop(job);
                wait(&|| !alive(pid) && !alive(grandchild));
                println!("job closed, both gone");
            }
            println!("PASS");
        }
        _ => anyhow::bail!("expected launch or check"),
    }
    Ok(())
}
