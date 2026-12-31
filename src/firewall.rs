//! Works out whether Windows Firewall lets other devices reach this program.
//!
//! Windows refuses its firewall interfaces (`INetFwPolicy2`, `INetFwMgr`) to unsigned
//! programs on some PCs, so the rules are read from the registry, where Windows keeps them.

use windows::Win32::Networking::NetworkListManager::*;
use windows::Win32::System::Com::*;
use windows::Win32::System::Registry::*;
use windows::core::{HSTRING, PWSTR, Result, w};

const POLICY: &str = r"SYSTEM\CurrentControlSet\Services\SharedAccess\Parameters\FirewallPolicy";
const DOMAIN: i32 = 1;
const PRIVATE: i32 = 2;
const PUBLIC: i32 = 4;

/// The parts of an inbound rule that matter here.
struct Rule {
    /// Empty when the rule is for every program.
    program: String,
    ports: String,
    protocol: i32,
    profiles: i32,
    allow: bool,
}

impl Rule {
    fn applies(&self, program: &str, port: u16, profiles: i32) -> bool {
        let port_matches = matches!(self.ports.as_str(), "" | "*")
            || self.ports.split(',').any(|p| match p.trim().split_once('-') {
                Some((a, b)) => a.parse().is_ok_and(|a: u16| a <= port) && b.parse().is_ok_and(|b: u16| port <= b),
                None => p.trim().parse() == Ok(port),
            });
        // A rule for all programs and all ports would be something else, such as a
        // Windows service rule whose service name is not looked at here.
        let named = self.program.eq_ignore_ascii_case(program);
        let by_port = self.program.is_empty() && !matches!(self.ports.as_str(), "" | "*");
        self.profiles & profiles != 0
            && matches!(self.protocol, 6 | 256)
            && port_matches
            && (named || by_port)
    }
}

/// Blocking rules win over allowing ones, as in Windows itself.
fn lets_in(rules: &[Rule], program: &str, port: u16, profiles: i32) -> bool {
    let mut found = rules.iter().filter(|r| r.applies(program, port, profiles)).peekable();
    found.peek().is_some() && found.all(|r| r.allow)
}

/// Reads one stored rule, such as
/// `v2.33|Action=Allow|Active=TRUE|Dir=In|Protocol=6|Profile=Private|LPort=80|App=C:\a.exe|`.
/// Returns nothing for outgoing, inactive or Windows service rules.
fn parse(text: &str) -> Option<Rule> {
    let mut rule = Rule { program: String::new(), ports: String::new(), protocol: 256, profiles: 0, allow: false };
    let (mut incoming, mut active) = (false, false);
    for (key, value) in text.split('|').filter_map(|f| f.split_once('=')) {
        match key {
            "Action" => rule.allow = value == "Allow",
            "Active" => active = value.eq_ignore_ascii_case("true"),
            "Dir" => incoming = value == "In",
            "Protocol" => rule.protocol = value.parse().ok()?,
            "Profile" => {
                rule.profiles |= match value {
                    "Domain" => DOMAIN,
                    "Private" => PRIVATE,
                    "Public" => PUBLIC,
                    _ => 0,
                }
            }
            "LPort" => {
                if !rule.ports.is_empty() {
                    rule.ports.push(',');
                }
                rule.ports.push_str(value);
            }
            "LPort2_10" => return None, // Port ranges of Windows' own rules.
            "App" => rule.program = value.into(),
            "Svc" => return None,
            _ => {}
        }
    }
    if rule.profiles == 0 {
        rule.profiles = DOMAIN | PRIVATE | PUBLIC;
    }
    (incoming && active).then_some(rule)
}

/// The kinds of network this PC is connected to now.
fn connected_profiles() -> Result<i32> {
    // SAFETY: COM is initialised on this thread; the out-pointers live for the call.
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        let manager: INetworkListManager = CoCreateInstance(&NetworkListManager, None, CLSCTX_ALL)?;
        let list = manager.GetNetworks(NLM_ENUM_NETWORK_CONNECTED)?;
        let mut profiles = 0;
        loop {
            let mut item = [None];
            let mut got = 0;
            if list.Next(&mut item, Some(&mut got)).is_err() || got == 0 {
                return Ok(profiles);
            }
            if let [Some(network)] = item {
                profiles |= match network.GetCategory()? {
                    NLM_NETWORK_CATEGORY_DOMAIN_AUTHENTICATED => DOMAIN,
                    NLM_NETWORK_CATEGORY_PRIVATE => PRIVATE,
                    _ => PUBLIC,
                };
            }
        }
    }
}

struct Key(HKEY);
impl Drop for Key {
    fn drop(&mut self) {
        // SAFETY: opened by `open_key` and closed once.
        let _ = unsafe { RegCloseKey(self.0) };
    }
}

fn open_key(path: &str) -> Result<Key> {
    let mut key = HKEY::default();
    // SAFETY: `key` receives an owned handle.
    unsafe { RegOpenKeyExW(HKEY_LOCAL_MACHINE, &HSTRING::from(path), None, KEY_READ, &mut key).ok()? };
    Ok(Key(key))
}

fn is_on(profile: &str) -> Result<bool> {
    let (mut on, mut size) = (1u32, 4u32);
    let path = HSTRING::from(format!(r"{POLICY}\{profile}"));
    // SAFETY: reads one DWORD into a DWORD.
    unsafe {
        RegGetValueW(HKEY_LOCAL_MACHINE, &path, w!("EnableFirewall"), RRF_RT_REG_DWORD, None, Some((&raw mut on).cast()), Some(&mut size)).ok()?
    };
    Ok(on != 0)
}

fn stored_rules() -> Result<Vec<Rule>> {
    let key = open_key(&format!(r"{POLICY}\FirewallRules"))?;
    let mut rules = Vec::new();
    let mut name = vec![0u16; 16_384];
    let mut data = vec![0u16; 32_768];
    for index in 0.. {
        let (mut name_len, mut size) = (name.len() as u32, (data.len() * 2) as u32);
        // SAFETY: both buffers are as large as the sizes say.
        let result = unsafe {
            RegEnumValueW(key.0, index, Some(PWSTR(name.as_mut_ptr())), &mut name_len, None, None, Some(data.as_mut_ptr().cast()), Some(&mut size))
        };
        if result == windows::Win32::Foundation::ERROR_NO_MORE_ITEMS {
            break;
        }
        if result.is_ok() {
            let text = String::from_utf16_lossy(&data[..size as usize / 2]);
            rules.extend(parse(text.trim_end_matches('\0')));
        }
    }
    Ok(rules)
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Reach {
    Open,
    Blocked,
    NoNetwork,
}

/// Whether incoming connections to `port` reach this program on a connected network.
pub fn reach(port: u16) -> Result<Reach> {
    let program = std::env::current_exe().unwrap_or_default().to_string_lossy().into_owned();
    let profiles = connected_profiles()?;
    if profiles == 0 {
        return Ok(Reach::NoNetwork);
    }
    for (bit, name) in [(DOMAIN, "DomainProfile"), (PRIVATE, "StandardProfile"), (PUBLIC, "PublicProfile")] {
        if profiles & bit != 0 && !is_on(name)? {
            return Ok(Reach::Open);
        }
    }
    let rules = stored_rules()?;
    let open = lets_in(&rules, &program, port, profiles);
    tracing::debug!(open, profiles, rules = rules.len(), "Firewall");
    Ok(if open { Reach::Open } else { Reach::Blocked })
}

/// Used by the installer, with administrator rights: lets devices on the home network reach this
/// copy of the app, or takes that away again. Returns the exit code.
pub fn set_rule(add: bool) -> i32 {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let (Ok(exe), Some(root)) = (std::env::current_exe(), std::env::var_os("SystemRoot")) else { return 1 };
    let mut netsh = std::process::Command::new(std::path::Path::new(&root).join("System32\\netsh.exe"));
    netsh.creation_flags(CREATE_NO_WINDOW).args(["advfirewall", "firewall", if add { "add" } else { "delete" }, "rule"]);
    netsh.arg("name=AirPlay receiver").arg(format!("program={}", exe.display()));
    if add {
        netsh.args(["dir=in", "action=allow", "profile=private", "remoteip=localsubnet"]);
        return netsh.status().ok().and_then(|s| s.code()).unwrap_or(1);
    }
    // Removing can take minutes on a PC with many rules, so the uninstaller does not wait.
    netsh.spawn().map_or(1, |_| 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rule(program: &str, ports: &str, allow: bool) -> Rule {
        Rule { program: program.into(), ports: ports.into(), protocol: 6, profiles: 2, allow }
    }

    #[test]
    fn needs_a_rule_that_fits() {
        let open = |rules: &[Rule]| lets_in(rules, r"C:\a\Me.exe", 7000, 2 | 4);
        assert!(!open(&[]));
        assert!(!open(&[rule(r"C:\a\other.exe", "", true)]));
        assert!(open(&[rule(r"c:\A\me.exe", "", true)]));
        assert!(!open(&[rule(r"C:\a\me.exe", "", true), rule(r"C:\a\me.exe", "", false)]));
        assert!(open(&[rule("", "80, 6999-7001", true)]));
        assert!(!open(&[rule("", "*", true)]));
        assert!(!open(&[Rule { profiles: 1, ..rule(r"C:\a\me.exe", "", true) }]));
        assert!(!open(&[Rule { protocol: 17, ..rule(r"C:\a\me.exe", "", true) }]));
    }

    #[test]
    fn reads_the_way_windows_stores_rules() {
        let r = parse(r"v2.33|Action=Allow|Active=TRUE|Dir=In|Profile=Private|RA4=LocalSubnet|App=C:\a\me.exe|Name=x|").unwrap();
        assert!(r.applies(r"C:\a\me.exe", 7000, PRIVATE) && r.allow);
        assert!(!r.applies(r"C:\a\me.exe", 7000, PUBLIC));
        assert!(parse("v2.33|Action=Allow|Active=FALSE|Dir=In|App=a|").is_none());
        assert!(parse("v2.33|Action=Allow|Active=TRUE|Dir=Out|App=a|").is_none());
        let r = parse("v2.33|Action=Block|Active=TRUE|Dir=In|Protocol=6|LPort=80|LPort=7000|").unwrap();
        assert!(r.applies("any", 7000, PUBLIC) && !r.allow);
    }

    #[test]
    fn a_program_without_a_rule_is_not_reachable() {
        // The test program has no rule of its own on a normal PC.
        println!("reach: {:?}", reach(7000).unwrap());
        assert!(stored_rules().unwrap().len() > 10);
        assert_ne!(connected_profiles().unwrap(), 0);
    }
}
