//! Windows Firewall rule check and UAC-elevated rule creation for PUNI Remote.

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FirewallState {
    Open,
    /// Open for every program and every sender: the rule of an earlier PUNI.
    Wide,
    Closed,
    Unknown(String),
}

#[cfg(windows)]
const RULE_NAME: &str = "PUNI Remote";
#[cfg(windows)]
const REMOVE_RULE: &str = "netsh advfirewall firewall delete rule name=\"PUNI Remote\"";

#[cfg(windows)]
fn port_matches(spec: &str, target: u16) -> bool {
    for part in spec.split(',') {
        let p = part.trim();
        if let Some((a, b)) = p.split_once('-') {
            if let (Ok(lo), Ok(hi)) = (a.trim().parse::<u16>(), b.trim().parse::<u16>()) {
                if (lo..=hi).contains(&target) {
                    return true;
                }
            }
        } else if let Ok(v) = p.parse::<u16>() {
            if v == target {
                return true;
            }
        }
    }
    false
}

/// The rules of the firewall as Windows keeps them. (`netsh` prints them in the
/// language of Windows, and a path with letters of another one as `?`.)
#[cfg(windows)]
fn stored_rules() -> Result<Vec<String>, String> {
    use windows_sys::Win32::Foundation::{ERROR_MORE_DATA, ERROR_NO_MORE_ITEMS, ERROR_SUCCESS};
    use windows_sys::Win32::System::Registry::{RegCloseKey, RegEnumValueW, RegOpenKeyExW, HKEY, HKEY_LOCAL_MACHINE, KEY_READ};

    let path = wide_null(r"SYSTEM\CurrentControlSet\Services\SharedAccess\Parameters\FirewallPolicy\FirewallRules");
    let mut key: HKEY = std::ptr::null_mut();
    let opened = unsafe { RegOpenKeyExW(HKEY_LOCAL_MACHINE, path.as_ptr(), 0, KEY_READ, &mut key) };
    if opened != ERROR_SUCCESS {
        return Err(format!("the firewall rules cannot be read (error {opened})"));
    }
    let mut rules = Vec::new();
    // The longest name a value can have, and room for the rule itself.
    let (mut name, mut data) = (vec![0u16; 16 * 1024], vec![0u16; 4 * 1024]);
    let mut index = 0u32;
    let end = loop {
        let (mut name_len, mut size) = (name.len() as u32, (data.len() * 2) as u32);
        let read = unsafe { RegEnumValueW(key, index, name.as_mut_ptr(), &mut name_len, std::ptr::null(), std::ptr::null_mut(), data.as_mut_ptr().cast(), &mut size) };
        match read {
            ERROR_SUCCESS => {
                let text = &data[..(size as usize / 2).min(data.len())];
                rules.push(String::from_utf16_lossy(text).trim_end_matches('\0').to_string());
                index += 1;
            }
            ERROR_MORE_DATA if data.len() < 1024 * 1024 => data.resize(data.len() * 2, 0),
            ERROR_NO_MORE_ITEMS => break Ok(()),
            other => break Err(format!("the firewall rules cannot be read (error {other})")),
        }
    };
    unsafe { RegCloseKey(key) };
    end.map(|()| rules)
}

/// `%ProgramFiles%\…` in a rule is written out.
#[cfg(windows)]
fn same_program(rule: &str, exe: &str) -> bool {
    let whole = rule.strip_prefix('%').and_then(|r| r.split_once('%')).and_then(|(name, rest)| Some(format!("{}{rest}", std::env::var(name).ok()?)));
    whole.as_deref().unwrap_or(rule).to_lowercase() == exe.to_lowercase()
}

/// What the rules mean for `exe` listening on `port`: whether they let the
/// phones in, and whether one shuts them out. Windows makes one of those when
/// its own question about PUNI is answered with "Cancel", and it counts more
/// than all that allow.
#[cfg(windows)]
fn weigh(rules: &[String], exe: &str, port: u16) -> (bool, bool) {
    let (mut tcp, mut udp, mut blocked) = (false, false, false);
    for rule in rules {
        let fields: Vec<(&str, &str)> = rule.split('|').filter_map(|f| f.split_once('=')).collect();
        let get = |key: &str| fields.iter().find(|(k, _)| *k == key).map(|(_, v)| *v);
        if get("Active") != Some("TRUE") || get("Dir") != Some("In") || !get("App").is_some_and(|app| same_program(app, exe)) {
            continue;
        }
        let mut ports = fields.iter().filter(|(k, _)| k.starts_with("LPort")).map(|(_, v)| *v).peekable();
        if ports.peek().is_some() && !ports.any(|p| port_matches(p, port)) {
            continue;
        }
        // (Without a number it is about every protocol.)
        let is = |number: &str| get("Protocol").is_none_or(|p| p == number);
        match get("Action") {
            Some("Block") => blocked |= is("6") || is("17"),
            // One that holds for some kinds of network only does not count: the
            // next Wi-Fi may be of another kind.
            Some("Allow") if get("Profile").is_none() => {
                tcp |= is("6");
                udp |= is("17");
            }
            _ => {}
        }
    }
    (tcp && udp && !blocked, blocked)
}

/// Whether a rule of ours opens `port` without naming a program, as earlier
/// versions made it. ([`weigh`] does not count it: it is not about PUNI alone.)
#[cfg(windows)]
fn too_wide(rules: &[String], port: u16) -> bool {
    let name = format!("Name={RULE_NAME}");
    rules.iter().any(|rule| {
        let fields: Vec<&str> = rule.split('|').collect();
        ["Action=Allow", "Active=TRUE", "Dir=In", name.as_str()].iter().all(|wanted| fields.contains(wanted))
            && !fields.iter().any(|f| f.starts_with("App="))
            && fields.iter().filter_map(|f| f.strip_prefix("LPort=")).any(|ports| port_matches(ports, port))
    })
}

#[cfg(windows)]
fn own_program() -> Result<String, String> {
    let exe = std::env::current_exe().map_err(|e| format!("the path of PUNI is not known: {e}"))?;
    Ok(crate::workspaces::clean_win_path(&exe))
}

/// Whether the firewall lets phones reach this very program on `port`. A rule for
/// another PUNI.exe does not count: the program may have been moved.
#[cfg(windows)]
pub fn firewall_status(port: u16) -> FirewallState {
    if port == 0 {
        return FirewallState::Unknown("invalid port".into());
    }
    let seen = own_program().and_then(|exe| {
        let rules = stored_rules()?;
        Ok((weigh(&rules, &exe, port), too_wide(&rules, port)))
    });
    match seen {
        // (Where another rule shuts PUNI out, that has to be seen to first.)
        Ok(((_, false), true)) => FirewallState::Wide,
        Ok(((true, _), _)) => FirewallState::Open,
        Ok(_) => FirewallState::Closed,
        Err(e) => FirewallState::Unknown(e),
    }
}

#[cfg(not(windows))]
pub fn firewall_status(_port: u16) -> FirewallState {
    FirewallState::Unknown("unsupported platform".into())
}

#[cfg(windows)]
fn wide_null(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// What opens the port, for `cmd.exe`: for this program only, and only for the
/// own network. (A phone that comes in through a VPN is not in it.) `blocked`:
/// a rule shuts the program out, so those about it have to go first.
#[cfg(windows)]
fn open_script(port: u16, exe: &str, blocked: bool) -> String {
    let add = |protocol: &str| {
        format!("netsh advfirewall firewall add rule name=\"{RULE_NAME}\" dir=in action=allow protocol={protocol} localport={port} remoteip=LocalSubnet profile=any program=\"{exe}\"")
    };
    let mut steps = vec![format!("{REMOVE_RULE} >nul 2>&1")];
    if blocked {
        steps.push(format!("netsh advfirewall firewall delete rule name=all dir=in program=\"{exe}\" >nul 2>&1"));
    }
    steps.extend([add("TCP"), add("UDP")]);
    format!("/c {}", steps.join(" & "))
}

/// Runs `cmd.exe` with the rights of an administrator: Windows asks for them.
#[cfg(windows)]
fn run_elevated(script: &str) -> Result<(), String> {
    use windows_sys::Win32::UI::Shell::ShellExecuteW;
    use windows_sys::Win32::UI::WindowsAndMessaging::SW_HIDE;

    let (verb, file, params) = (wide_null("runas"), wide_null("cmd.exe"), wide_null(script));
    let ret = unsafe { ShellExecuteW(std::ptr::null_mut(), verb.as_ptr(), file.as_ptr(), params.as_ptr(), std::ptr::null(), SW_HIDE) };
    match ret as isize {
        code if code > 32 => Ok(()),
        5 => Err(say!("Administrator permission was denied or cancelled.", "Bạn chưa cho phép bằng quyền quản trị, nên chưa có gì thay đổi.")),
        code => Err(format!("ShellExecuteW failed with code {code}")),
    }
}

/// Waits for what was started elevated: it is done a moment after Windows has
/// asked. (Called on a thread of its own.)
#[cfg(windows)]
fn until(done: impl Fn() -> bool) -> Result<(), String> {
    for _ in 0..60 {
        if done() {
            return Ok(());
        }
        std::thread::sleep(std::time::Duration::from_millis(250));
    }
    Err(say!("Windows did not change the firewall rule.", "Windows chưa đổi được quy tắc tường lửa."))
}

/// Opens Windows Firewall inbound TCP & UDP rules named `"PUNI Remote"` for `port`
/// via an elevated prompt, and waits until they are there.
#[cfg(windows)]
pub fn open_firewall(port: u16) -> Result<(), String> {
    if port == 0 {
        return Err("port must be between 1 and 65535".into());
    }
    let exe = own_program()?;
    let blocked = stored_rules().is_ok_and(|rules| weigh(&rules, &exe, port).1);
    run_elevated(&open_script(port, &exe, blocked))?;
    until(|| firewall_status(port) == FirewallState::Open)
}

/// Takes the rules named `"PUNI Remote"` away again.
#[cfg(windows)]
pub fn close_firewall(port: u16) -> Result<(), String> {
    run_elevated(&format!("/c {REMOVE_RULE}"))?;
    until(|| !matches!(firewall_status(port), FirewallState::Open | FirewallState::Wide))
}

#[cfg(not(windows))]
pub fn open_firewall(_port: u16) -> Result<(), String> {
    Err("Windows Firewall configuration is only available on Windows".into())
}

#[cfg(not(windows))]
pub fn close_firewall(_port: u16) -> Result<(), String> {
    Err("Windows Firewall configuration is only available on Windows".into())
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    const EXE: &str = r"C:\Users\Quỳnh & Co\PUNI\PUNI.exe";

    fn rule(action: &str, protocol: u8, port: &str, app: &str, more: &str) -> String {
        let port = if port.is_empty() { String::new() } else { format!("LPort={port}|") };
        format!("v2.30|Action={action}|Active=TRUE|Dir=In|Protocol={protocol}|{port}{more}App={app}|Name=PUNI Remote|")
    }

    #[test]
    fn only_a_rule_for_this_program_and_port_lets_phones_in() {
        let ours = |port: &str, app: &str, more: &str| vec![rule("Allow", 6, port, app, more), rule("Allow", 17, port, app, more)];
        assert_eq!(weigh(&ours("18765", EXE, "RA4=LocalSubnet|RA6=LocalSubnet|"), EXE, 18765), (true, false));
        assert_eq!(weigh(&ours("18765", &EXE.to_uppercase(), ""), EXE, 18765), (true, false));
        // Another port, another program, none at all, only one of the two protocols.
        assert_eq!(weigh(&ours("18765", EXE, ""), EXE, 19000), (false, false));
        assert_eq!(weigh(&ours("18765", r"D:\old\PUNI.exe", ""), EXE, 18765), (false, false));
        assert_eq!(weigh(&["v2.30|Action=Allow|Active=TRUE|Dir=In|Protocol=6|LPort=18765|Name=PUNI Remote|".to_string()], EXE, 18765), (false, false));
        assert_eq!(weigh(&ours("18765", EXE, "")[..1], EXE, 18765), (false, false));
        assert_eq!(weigh(&[], EXE, 18765), (false, false));
        // Switched off, or for private networks only.
        let off: Vec<String> = ours("18765", EXE, "").iter().map(|r| r.replace("Active=TRUE", "Active=FALSE")).collect();
        assert_eq!(weigh(&off, EXE, 18765), (false, false));
        assert_eq!(weigh(&ours("18765", EXE, "Profile=Private|"), EXE, 18765), (false, false));
        // "Cancel" in Windows' own question shuts the program out, whatever else allows it.
        let mut shut = ours("18765", EXE, "");
        shut.push(rule("Block", 6, "", EXE, "Profile=Public|"));
        assert_eq!(weigh(&shut, EXE, 18765), (false, true));
        shut.push(rule("Block", 6, "", r"D:\other.exe", ""));
        assert_eq!(weigh(&shut[..2], EXE, 18765), (true, false));
    }

    #[test]
    fn a_rule_for_every_program_is_known_as_too_wide() {
        // As the first PUNI Remote made it, with netsh and without a program.
        let old = |port: &str| format!("v2.30|Action=Allow|Active=TRUE|Dir=In|Protocol=6|LPort={port}|Name=PUNI Remote|");
        assert!(too_wide(&[rule("Allow", 6, "443", EXE, ""), old("18765")], 18765));
        assert!(!too_wide(&[old("18765")], 19000));
        assert!(!too_wide(&[old("18765").replace("Active=TRUE", "Active=FALSE")], 18765));
        assert!(!too_wide(&[old("18765").replace("Action=Allow", "Action=Block")], 18765));
        // Somebody else's rule, and ours for this program only.
        assert!(!too_wide(&[old("18765").replace("PUNI Remote", "Other")], 18765));
        assert!(!too_wide(&[rule("Allow", 6, "18765", EXE, "RA4=LocalSubnet|")], 18765));
    }

    #[test]
    fn the_port_is_opened_for_puni_and_the_own_network_only() {
        let script = open_script(18765, EXE, false);
        let steps: Vec<&str> = script.strip_prefix("/c ").unwrap().split(" & netsh ").collect();
        assert_eq!(steps.len(), 3, "{script}");
        for (step, protocol) in steps[1..].iter().zip(["TCP", "UDP"]) {
            for part in [format!("protocol={protocol} "), "localport=18765 ".into(), "remoteip=LocalSubnet ".into(), format!("program=\"{EXE}\""), "action=allow ".into()] {
                assert!(step.contains(&part), "{part} in {step}");
            }
        }
        assert!(!script.contains("name=all"));
        // What shuts it out goes first.
        let script = open_script(18765, EXE, true);
        let gone = script.find(&format!("delete rule name=all dir=in program=\"{EXE}\"")).unwrap();
        assert!(gone < script.find("add rule").unwrap(), "{script}");
    }

    #[test]
    fn the_rules_of_this_pc_can_be_read() {
        let rules = stored_rules().unwrap();
        assert!(rules.iter().any(|r| r.contains("|Dir=In|") && r.contains("|App=")), "{} rules", rules.len());
        assert_eq!(firewall_status(0), FirewallState::Unknown("invalid port".into()));
    }
}
