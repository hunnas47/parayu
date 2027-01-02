//! First-time setup, and checking what is missing.

use std::fs;
use std::io::{IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use crate::{Res, data, home, languages, models};

/// Command, and its package on Debian/Ubuntu/Mint, Fedora and Arch.
const TOOLS: [(&str, [&str; 3]); 4] = [
    ("parec", ["pulseaudio-utils", "pulseaudio-utils", "libpulse"]),
    ("xdotool", ["xdotool", "xdotool", "xdotool"]),
    ("notify-send", ["libnotify-bin", "libnotify", "libnotify"]),
    ("curl", ["curl", "curl", "curl"]),
];

fn has(cmd: &str) -> bool {
    std::env::var_os("PATH").is_some_and(|p| std::env::split_paths(&p).any(|d| d.join(cmd).is_file()))
}

pub fn needs_x11() -> Res<()> {
    if std::env::var_os("WAYLAND_DISPLAY").is_some() {
        return Err("Mindu can't type on Wayland yet. Log in to an X11 (Xorg) session.".into());
    }
    if std::env::var_os("DISPLAY").is_none() {
        return Err("There is no X11 display here.".into());
    }
    Ok(())
}

/// Tells what is missing and how to get it. True: nothing.
fn tools() -> bool {
    let missing: Vec<_> = TOOLS.iter().filter(|(c, _)| !has(c)).collect();
    if missing.is_empty() {
        return true;
    }
    println!("Missing: {}", missing.iter().map(|(c, _)| *c).collect::<Vec<_>>().join(", "));
    for (i, (pm, install)) in [("apt", "sudo apt install"), ("dnf", "sudo dnf install"), ("pacman", "sudo pacman -S")].into_iter().enumerate() {
        if has(pm) {
            println!("  {install} {}", missing.iter().map(|(_, p)| p[i]).collect::<Vec<_>>().join(" "));
            break;
        }
    }
    false
}

fn ask(question: &str) -> Res<String> {
    print!("{question} ");
    std::io::stdout().flush()?;
    let mut s = String::new();
    std::io::stdin().read_line(&mut s)?;
    Ok(s.trim().to_lowercase())
}

/// The codes of languages given by code or name, without repeats.
fn codes<'a>(langs: impl Iterator<Item = &'a str>) -> Res<Vec<&'static str>> {
    let codes: Vec<_> = langs.map(|l| models::code(l).ok_or_else(|| format!("There is no language \"{l}\"."))).collect::<Result<_, _>>()?;
    Ok(crate::once_each(codes.into_iter()))
}

pub fn setup(args: &[&str]) -> Res<()> {
    let ready = tools();
    if !has("curl") {
        return Err("Install what is missing, then run this again.".into());
    }
    let typed = std::io::stdin().is_terminal();
    let langs = if !args.is_empty() {
        codes(args.iter().copied())?
    } else if typed {
        for m in models::all() {
            println!("{:>4} MB  {}", m.megabytes(), m.langs.iter().map(|(c, n)| format!("{n} ({c})")).collect::<Vec<_>>().join(", "));
        }
        println!();
        loop {
            let answer = ask("Which languages? The main one first, e.g. \"ml en\":")?;
            match codes(answer.split([' ', ',']).filter(|s| !s.is_empty())) {
                Ok(l) => break l,
                Err(e) => println!("{e} Use the codes in brackets above."),
            }
        }
    } else {
        return Err("Which languages? e.g. mindu setup ml en".into());
    };
    if langs.is_empty() {
        return Err("No language chosen.".into());
    }
    for l in &langs {
        let m = models::find(l).unwrap();
        if !m.path().exists() {
            println!("Downloading {} ({} MB)", models::name(l), m.megabytes());
            m.download()?;
        }
    }
    // what was set up before stays
    let mut all = if data().join("languages").exists() { languages() } else { Vec::new() };
    all.retain(|l| !langs.contains(&l.as_str()));
    let all: Vec<&str> = langs.iter().copied().chain(all.iter().map(String::as_str)).collect();
    fs::write(data().join("languages"), all.join(" ") + "\n")?;
    fs::write(data().join("lang"), langs[0])?;
    println!("Languages: {}", all.iter().map(|l| models::name(l)).collect::<Vec<_>>().join(", "));
    shortcut(typed)?;
    if let Err(e) = needs_x11() {
        println!("\nNote: {e}");
    } else if ready {
        println!("\nReady. Press the shortcut, speak, and press it again to stop.");
    }
    Ok(())
}

fn i3_config() -> Option<PathBuf> {
    [".config/i3/config", ".i3/config"].into_iter().map(home).find(|p| p.exists())
}

/// Lines of an i3 config that use Ctrl+Space.
fn taken(config: &str) -> Option<&str> {
    config.lines().map(str::trim).find(|l| {
        let l = l.to_lowercase();
        l.starts_with("bindsym") && l.split_whitespace().any(|w| w == "control+space" || w == "ctrl+space")
    })
}

/// The modifier for i3 shortcuts: `$mod` if the config sets it, or else the one it moves windows with.
fn modifier(config: &str) -> &str {
    let mut lines = config.lines().map(|l| l.split_whitespace().collect::<Vec<_>>());
    if lines.clone().any(|l| l.starts_with(&["set", "$mod"])) {
        return "$mod";
    }
    lines.find_map(|l| if let ["floating_modifier", m, ..] = l[..] { Some(m) } else { None }).unwrap_or("Mod4")
}

fn shortcut(typed: bool) -> Res<()> {
    let exe = std::env::current_exe()?;
    let exe = exe.display();
    let i3 = Command::new("pgrep").args(["-x", "i3"]).stdout(Stdio::null()).status().is_ok_and(|s| s.success());
    let Some(path) = i3_config().filter(|_| i3) else {
        println!("\nAdd a keyboard shortcut in your desktop's settings, such as Ctrl+Space, that runs:\n  {exe}");
        println!("And if you use several languages, another one for:\n  {exe} lang next");
        return Ok(());
    };
    let config = fs::read_to_string(&path)?;
    if config.contains(&format!("{exe}\n")) {
        return Ok(());
    }
    let key = modifier(&config);
    let lines = format!(
        "\n# Voice typing (mindu): press to start, press again to stop\n\
         bindsym --release Control+space exec --no-startup-id {exe}\n\
         bindsym --release {key}+Ctrl+space exec --no-startup-id {exe} lang next\n\
         bindsym --release {key}+Ctrl+Escape exec --no-startup-id {exe} cancel\n"
    );
    if let Some(l) = taken(&config) {
        println!("\nCtrl+Space is already used in {}:\n  {l}\nPick other keys and add these lines yourself:\n{lines}", path.display());
        return Ok(());
    }
    if !typed || !matches!(ask(&format!("\nAdd Ctrl+Space to {}? [y/N]", path.display()))?.as_str(), "y" | "yes") {
        println!("\nTo add the shortcut yourself:\n{lines}");
        return Ok(());
    }
    add_to_i3(&path, &config, &lines)
}

fn add_to_i3(path: &Path, config: &str, lines: &str) -> Res<()> {
    let backup = path.with_file_name("config.before-mindu");
    if !backup.exists() {
        fs::write(&backup, config)?;
    }
    fs::write(path, format!("{}\n{lines}", config.trim_end()))?;
    if !Command::new("i3").args(["-C", "-c"]).arg(path).stdout(Stdio::null()).status()?.success() {
        fs::write(path, config)?;
        println!("i3 did not accept the shortcut, so its config is as it was. To add it yourself, with other keys:\n{lines}");
        return Ok(());
    }
    let _ = Command::new("i3-msg").args(["-q", "reload"]).status();
    println!("Added. The old config is in {}.", backup.display());
    Ok(())
}

pub fn doctor() -> Res<()> {
    let mut ok = tools();
    if ok {
        println!("ok  tools");
    }
    match needs_x11() {
        Ok(()) => println!("ok  X11"),
        Err(e) => {
            println!("--  {e}");
            ok = false;
        }
    }
    for l in languages() {
        match crate::model_for(&l) {
            Ok(_) => println!("ok  {}", models::name(&l)),
            Err(e) => {
                println!("--  {e}");
                ok = false;
            }
        }
    }
    if ok { Ok(()) } else { Err("Something is missing; see above.".into()) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_ctrl_space() {
        assert!(taken("bindsym --release Control+space exec foo\n").is_some());
        assert!(taken("  bindsym Ctrl+Space exec foo").is_some());
        assert!(taken("# bindsym Control+space exec foo\nbindsym $mod+Ctrl+space exec x\nbindsym $mod+space exec y").is_none());
    }

    #[test]
    fn uses_the_modifier_i3_knows() {
        assert_eq!(modifier("set $mod Mod1\nfloating_modifier $mod\n"), "$mod");
        assert_eq!(modifier("floating_modifier Mod1\n"), "Mod1");
        assert_eq!(modifier("# set $mod Mod4\nset $super Mod4\n  floating_modifier $super normal\n"), "$super");
        assert_eq!(modifier("set $mode resize\n"), "Mod4");
    }

    #[test]
    fn languages_are_understood() {
        assert_eq!(codes(["Malayalam", "EN", "ml"].into_iter()).unwrap(), ["ml", "en"]);
        assert_eq!(codes(["ml", "xx"].into_iter()).unwrap_err().to_string(), "There is no language \"xx\".");
        assert!(codes([].into_iter()).unwrap().is_empty());
    }
}
