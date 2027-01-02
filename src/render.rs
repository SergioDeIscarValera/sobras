//! Spreads the frames of a Blender scene over the pool.

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;

use serde::Deserialize;

use crate::Result;
use crate::agent::Scratch;
use crate::items::Items;
use crate::line::{Line, surprise};
use crate::process;
use crate::programs::{BLENDER, blenders};
use crate::protocol::{Listed, Outcome, Printed, Program, Reply, Request};
use crate::submit::{self, Order};

const SCRIPT: &str = include_str!("render.py");
const FILM: &str = include_str!("film.py");
/// What Blender ends with when the script fails.
const FAILED: &str = "3";

pub struct Shot {
    pub scene: PathBuf,
    pub frames: Option<String>,
    pub inputs: Vec<PathBuf>,
    pub to: PathBuf,
    pub video: Option<PathBuf>,
    pub version: Option<String>,
    pub incomplete: bool,
    pub retries: u32,
    pub keep: Option<PathBuf>,
    pub hosts: Vec<String>,
}

/// What a machine sees when it opens the scene.
#[derive(Deserialize)]
struct Scene {
    frames: [i64; 3],
    engine: String,
    rate: f64,
    extension: String,
    missing: Vec<String>,
    unbaked: Vec<String>,
}

/// The version that most machines have, or the newest of those.
fn choose(machines: &[Listed], wanted: Option<String>) -> Result<String> {
    let mut count = BTreeMap::new();
    let here = machines.iter().filter(|one| one.working.is_some());
    let here: Vec<_> = here.filter_map(|one| one.machine.as_ref()).collect();
    for version in here.iter().filter_map(|machine| machine.programs.get(BLENDER)).flatten() {
        *count.entry(version).or_insert(0) += 1;
    }
    let number = |version: &str| -> Vec<u32> {
        version.split('.').map(|part| part.parse().unwrap_or(0)).collect()
    };
    let most = count.iter().max_by_key(|(version, count)| (**count, number(version)));
    let version = match (wanted, most) {
        (Some(wanted), _) if count.contains_key(&wanted) => wanted,
        (Some(wanted), _) => return Err(format!("no machine here has Blender {wanted}").into()),
        (None, Some((version, _))) => version.to_string(),
        (None, None) => {
            return Err(
                "no machine here has Blender: `sobras join --blender PATH` says where".into()
            );
        }
    };
    eprintln!("with Blender {version}, on {} machines", count[&version]);
    for machine in here {
        let versions = machine.programs.get(BLENDER).into_iter().flatten();
        let versions: Vec<_> = versions.map(String::as_str).collect();
        if !versions.contains(&version.as_str()) {
            let has = if versions.is_empty() { "none".into() } else { versions.join(" and ") };
            eprintln!("  {} stays out: it has {has}", machine.host);
        }
    }
    Ok(version)
}

/// Opens the scene in some machine of the pool, that has to bring it first.
fn look_there(line: &Line, order: Order) -> Result<Scene> {
    let finished = submit::ask(line, order)?;
    let Outcome::Ended { code, output, errors, .. } = finished.result? else {
        return Err(surprise());
    };
    let text = |printed| match printed {
        Printed::Text(text) => text,
        Printed::Stored(_) => String::new(),
    };
    read_scene(code, &text(output), &text(errors))
}

/// Opens the scene here, with only what was going to be sent. So nobody waits
/// for one machine to bring a large scene just to look at it.
fn look_here(blender: &Path, order: Order) -> Result<Scene> {
    let scratch = Scratch(std::env::temp_dir().join(format!("sobras-look-{}", std::process::id())));
    let folder = scratch.0.join("piece");
    fs::create_dir_all(&folder)?;
    submit::lay_out(&order.inputs, &folder)?;
    if let Some((name, text)) = order.script {
        fs::write(folder.join(name), text)?;
    }
    let mut command = order.command;
    command[0] = blender.to_str().ok_or("Blender is in a folder whose name is not text")?.into();
    let printed = [scratch.0.join("output"), scratch.0.join("errors")];
    let files = [File::create(&printed[0])?, File::create(&printed[1])?];
    let [output, errors] = files.map(Stdio::from);
    let threads = std::thread::available_parallelism()?.get();
    let code =
        process::start(&command, &folder, &[], threads, [Stdio::null(), output, errors])?.wait()?.0;
    let text =
        |path| Ok::<_, std::io::Error>(String::from_utf8_lossy(&fs::read(path)?).into_owned());
    read_scene(code, &text(&printed[0])?, &text(&printed[1])?)
}

fn read_scene(code: i32, output: &str, errors: &str) -> Result<Scene> {
    let answer = output.lines().find_map(|line| line.strip_prefix("@sobras "));
    match answer {
        Some(answer) if code == 0 => Ok(serde_json::from_str(answer)?),
        _ => Err(format!("Blender could not open the scene:\n{output}{errors}").into()),
    }
}

/// Puts the images together with the Blender of this machine: they are here
/// already, and sending them out again would take longer than this does.
fn film(blender: &Path, images: &[PathBuf], rate: f64, video: &Path) -> Result<()> {
    let task = serde_json::json!({ "images": images, "rate": rate, "video": video });
    let mut child = Command::new(blender)
        .args(["--background", "--factory-startup", "--python-exit-code", FAILED])
        .args(["--python-expr", FILM])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    // It fits in the pipe or Blender reads it: nothing is printed before that.
    let sent = writeln!(child.stdin.take().expect("it was asked for"), "{task}");
    let output = child.wait_with_output()?;
    if output.status.success() && sent.is_ok() && video.exists() {
        return Ok(());
    }
    let said = [output.stdout, output.stderr].concat();
    Err(format!("Blender could not make the video:\n{}", String::from_utf8_lossy(&said)).into())
}

pub fn run(line: Arc<Line>, shot: Shot) -> Result<bool> {
    let Reply::Machines(machines) = line.ask(&Request::Machines)? else { return Err(surprise()) };
    let version = choose(&machines, shot.version)?;
    let here = blenders(&[]);
    // Better now than after a night of work.
    let video = match shot.video {
        Some(video) if video.extension().is_none_or(|kind| kind != "mp4") => {
            return Err(format!("{}: the video has to end in .mp4", video.display()).into());
        }
        Some(video) => {
            let blender =
                here.get(&version).or_else(|| here.last_key_value().map(|(_, path)| path));
            let blender = blender.ok_or("the video is made here, and here is no Blender")?;
            Some((blender, std::path::absolute(video)?))
        }
        None => None,
    };
    let name = shot.scene.file_name().and_then(|name| name.to_str());
    let name = name.ok_or("the scene has no usable name")?;
    let order = |mode: &str| Order {
        command: [
            BLENDER,
            "--background",
            // Whatever each user has changed in their Blender stays out.
            "--factory-startup",
            // Or a name that starts with a dash would be an option.
            &format!("./{name}"),
            "--python-exit-code",
            FAILED,
            "--python",
            "sobras-render.py",
            "--",
            &version,
            mode,
        ]
        .map(Into::into)
        .into(),
        items: Items::from_iter([""]),
        split: None,
        join: None,
        inputs: [&shot.scene].into_iter().chain(&shot.inputs).cloned().collect(),
        script: Some(("sobras-render.py", SCRIPT)),
        to: shot.to.clone(),
        threads: None,
        measured: false,
        os: None,
        hosts: shot.hosts.clone(),
        program: Some(Program { name: BLENDER.into(), version: version.clone() }),
        warm: false,
        pairs: false,
        retries: shot.retries,
        keep: shot.keep.clone(),
        check: 0.0,
        env: Vec::new(),
        skip: Vec::new(),
        checkpoint: Vec::new(),
        follow: false,
        lanes: 0,
        team: Vec::new(),
        open: false,
    };
    let scene = match here.get(&version) {
        Some(blender) => look_here(blender, order("look"))?,
        None => look_there(&line, order("look"))?,
    };
    if !scene.missing.is_empty() && !shot.incomplete {
        return Err(format!(
            "the scene uses files that were not sent. Pack them in Blender, or add --input:\n  {}",
            scene.missing.join("\n  ")
        )
        .into());
    }
    if !scene.unbaked.is_empty() && !shot.incomplete {
        return Err(format!(
            "the scene has simulations that need the frame before, and it may be on another \
             machine. Bake them in Blender, and add --input if they are saved in a folder:\n  {}",
            scene.unbaked.join("\n  ")
        )
        .into());
    }
    let [first, last, step] = scene.frames;
    let items = match shot.frames {
        Some(frames) => submit::items(&frames)?,
        None => (first..=last).step_by(step.max(1) as usize).map(|at| at.to_string()).collect(),
    };
    eprintln!("{} frames, with {}", items.len(), scene.engine);
    let Some((blender, video)) = video else {
        return submit::run(line, Order { items, warm: true, pairs: true, ..order("work") });
    };
    let to = std::path::absolute(&shot.to)?;
    let image = |frame: &str| -> Result<PathBuf> {
        Ok(to.join(format!("{:04}{}", frame.parse::<i64>()?, scene.extension)))
    };
    let images = (0..items.len()).map(|at| image(items.get(at))).collect::<Result<Vec<_>>>()?;
    let whole = submit::run(line, Order { items, warm: true, pairs: true, ..order("work") })?;
    if whole {
        film(blender, &images, scene.rate, &video)?;
        eprintln!("{} is ready", video.display());
    } else {
        eprintln!("there is no video, because some frames are missing");
    }
    Ok(whole)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::id::Id;
    use crate::protocol::Machine;

    fn machine(host: &str, versions: &[&str]) -> Listed {
        let versions = versions.iter().map(|version| version.to_string()).collect();
        let machine = Machine {
            host: host.into(),
            os: "linux".into(),
            threads: 8,
            run: 1,
            programs: BTreeMap::from([(BLENDER.into(), versions)]),
            port: 0,
            memory: 0,
            near: None,
            bf16: None,
        };
        Listed {
            key: Id([1; 32]),
            role: None,
            machine: Some(machine),
            working: Some(0),
            slow: vec![],
            paused: false,
        }
    }

    #[test]
    fn takes_the_version_that_most_machines_have() {
        let mut pool = vec![machine("a", &["5.3.0"]), machine("b", &["5.3.1", "5.3.0"])];
        assert_eq!(choose(&pool, None).unwrap(), "5.3.0");
        assert_eq!(choose(&pool, Some("5.3.1".into())).unwrap(), "5.3.1");
        assert!(choose(&pool, Some("5.2.0".into())).is_err());
        pool[0].working = None;
        assert_eq!(choose(&pool, None).unwrap(), "5.3.1");
        assert_eq!(choose(&[machine("a", &["5.9.0", "5.10.0"])], None).unwrap(), "5.10.0");
        assert!(choose(&[machine("a", &[])], None).is_err());
    }
}
