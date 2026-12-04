//! Windows settings: a small, FIXED list of everyday settings.
//!
//!   get_settings     safe      theme, volume/mute, brightness, battery,
//!                              power plan, Wi-Fi network
//!   change_setting   mutating  ONE of: theme (dark/light), volume, mute,
//!                              brightness, power_plan
//!
//! Why a dedicated tool instead of execute_command: the shell route
//! (reg, powercfg, netsh…) is classified PRIVILEGED, so every "turn the volume
//! down" would cost the user an approval, and a shell can change anything.
//! This tool can only touch the five settings above, with checked values,
//! every change is easy to undo (the result says what it was before), so it
//! is MUTATING. Firewall, Defender, Wi-Fi on/off, accounts, drivers and the
//! registry in general are deliberately NOT reachable here.
//!
//! Same safety pattern as desktop.rs: fixed PowerShell scripts sent with
//! -EncodedCommand, every value travels in an environment variable.
//! Benchmark: AICOWORKER_SETTINGS_MOCK=<json file> makes both tools read and
//! write that file instead of the real PC.

use crate::tools::desktop::run_ps_json_for;
use serde::Serialize;
use serde_json::{json, Map, Value};

const PS_TIMEOUT_SECS: u64 = 40;

#[derive(Debug, Clone, PartialEq)]
pub enum Change {
    Theme { dark: bool, scope: &'static str },
    Volume(Level),
    Mute(bool),
    Brightness(Level),
    PowerPlan(&'static str),
}

/// A 0-100 level, or a step up/down from the current one.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Level {
    To(i64),
    By(i64),
}

#[derive(Serialize, Debug)]
pub struct ChangeResult {
    pub setting: String,
    pub previous: Value,
    pub now: Value,
    pub note: Option<String>,
}

fn level(v: &Value, what: &str) -> Result<Level, String> {
    let bad = || format!("{} must be a number 0-100, or a step like \"+10\" / \"-10\".", what);
    let n = match v {
        Value::Number(n) => return n.as_f64().map(|f| Level::To(f.round() as i64)).filter(|l| matches!(l, Level::To(x) if (0..=100).contains(x))).ok_or_else(bad),
        Value::String(s) => s.trim().trim_end_matches('%').trim().to_string(),
        _ => return Err(bad()),
    };
    if let Some(step) = n.strip_prefix('+').or_else(|| n.strip_prefix("up ")) {
        let s: i64 = step.trim().parse().map_err(|_| bad())?;
        return if (1..=100).contains(&s) { Ok(Level::By(s)) } else { Err(bad()) };
    }
    if let Some(step) = n.strip_prefix('-').or_else(|| n.strip_prefix("down ")) {
        let s: i64 = step.trim().parse().map_err(|_| bad())?;
        return if (1..=100).contains(&s) { Ok(Level::By(-s)) } else { Err(bad()) };
    }
    let x: i64 = n.parse::<f64>().map_err(|_| bad())?.round() as i64;
    if (0..=100).contains(&x) { Ok(Level::To(x)) } else { Err(bad()) }
}

/// Checks the model's arguments. Pure: unit-tested.
pub fn parse_change(args: &Value) -> Result<Change, String> {
    let setting = args.get("setting").and_then(|v| v.as_str()).unwrap_or("").trim().to_lowercase().replace([' ', '-'], "_");
    let value = args.get("value").cloned().unwrap_or(Value::Null);
    let text = value.as_str().map(|s| s.trim().to_lowercase()).unwrap_or_default();
    match setting.as_str() {
        "theme" | "dark_mode" | "mode" => {
            let dark = match text.as_str() {
                "dark" => true,
                "light" => false,
                "on" | "true" | "yes" if setting == "dark_mode" => true,
                "off" | "false" | "no" if setting == "dark_mode" => false,
                _ => match (&value, setting.as_str()) {
                    (Value::Bool(b), "dark_mode") => *b,
                    _ => return Err("theme value must be \"dark\" or \"light\".".into()),
                },
            };
            let scope = match args.get("scope").and_then(|v| v.as_str()).unwrap_or("both").trim().to_lowercase().as_str() {
                "both" | "" | "all" => "both",
                "apps" | "app" => "apps",
                "system" | "windows" | "taskbar" => "system",
                other => return Err(format!("scope '{}' is not valid; use both, apps or system.", other)),
            };
            Ok(Change::Theme { dark, scope })
        }
        "volume" | "sound" => Ok(Change::Volume(level(&value, "volume")?)),
        "mute" => match (&value, text.as_str()) {
            (Value::Bool(b), _) => Ok(Change::Mute(*b)),
            (_, "true" | "on" | "yes" | "mute") => Ok(Change::Mute(true)),
            (_, "false" | "off" | "no" | "unmute") => Ok(Change::Mute(false)),
            _ => Err("mute value must be true or false.".into()),
        },
        "unmute" => Ok(Change::Mute(false)),
        "brightness" => Ok(Change::Brightness(level(&value, "brightness")?)),
        "power_plan" | "power_mode" | "power" => match text.replace([' ', '-'], "_").as_str() {
            "balanced" => Ok(Change::PowerPlan("balanced")),
            "power_saver" | "saver" | "battery_saver" | "low" => Ok(Change::PowerPlan("power_saver")),
            "high_performance" | "performance" | "high" => Ok(Change::PowerPlan("high_performance")),
            _ => Err("power_plan value must be balanced, power_saver or high_performance.".into()),
        },
        "" => Err("Say which setting to change: theme, volume, mute, brightness or power_plan.".into()),
        other => Err(format!(
            "'{}' can't be changed by this tool. It can only change: theme (dark/light), volume, mute, brightness, power_plan. \
             Settings like the firewall, Windows Defender/antivirus, Wi-Fi or Bluetooth on/off, accounts, updates and drivers are deliberately not available; tell the user to change those in Windows Settings themselves.",
            other
        )),
    }
}

fn apply_level(cur: i64, l: Level) -> i64 {
    match l {
        Level::To(x) => x,
        Level::By(d) => (cur + d).clamp(0, 100),
    }
}

// ---------------------------------------------------------------
// PowerShell scripts (constants; values come from $env:AICW_*)
// ---------------------------------------------------------------

const AUDIO_CS: &str = r#"
$aicwAudio = @'
using System; using System.Runtime.InteropServices;
[Guid("5CDF2C82-841E-4546-9722-0CF74078229A"), InterfaceType(ComInterfaceType.InterfaceIsIUnknown)]
interface IAicwEndpointVolume {
  int f(); int g(); int h(); int i();
  int SetMasterVolumeLevelScalar(float fLevel, Guid ctx);
  int j();
  int GetMasterVolumeLevelScalar(out float pfLevel);
  int k(); int l(); int m(); int n();
  int SetMute([MarshalAs(UnmanagedType.Bool)] bool bMute, Guid ctx);
  int GetMute(out bool pbMute);
}
[Guid("D666063F-1587-4E43-81F1-B948E807363F"), InterfaceType(ComInterfaceType.InterfaceIsIUnknown)]
interface IAicwDevice { int Activate(ref Guid id, int clsCtx, int p, out IAicwEndpointVolume aev); }
[Guid("A95664D2-9614-4F35-A746-DE8DB63617E6"), InterfaceType(ComInterfaceType.InterfaceIsIUnknown)]
interface IAicwEnumerator { int f(); int GetDefaultAudioEndpoint(int dataFlow, int role, out IAicwDevice endpoint); }
[ComImport, Guid("BCDE0395-E52F-467C-8E3D-C4579291692E")] class AicwEnumeratorCom { }
public class AicwAudio {
  static IAicwEndpointVolume Vol() {
    var e = new AicwEnumeratorCom() as IAicwEnumerator;
    IAicwDevice dev = null;
    Marshal.ThrowExceptionForHR(e.GetDefaultAudioEndpoint(0, 1, out dev));
    IAicwEndpointVolume v = null;
    var id = typeof(IAicwEndpointVolume).GUID;
    Marshal.ThrowExceptionForHR(dev.Activate(ref id, 23, 0, out v));
    return v;
  }
  public static int GetVolume() { float x; Marshal.ThrowExceptionForHR(Vol().GetMasterVolumeLevelScalar(out x)); return (int)Math.Round(x * 100); }
  public static void SetVolume(int p) { Marshal.ThrowExceptionForHR(Vol().SetMasterVolumeLevelScalar(p / 100f, Guid.Empty)); }
  public static bool GetMute() { bool m; Marshal.ThrowExceptionForHR(Vol().GetMute(out m)); return m; }
  public static void SetMute(bool m) { Marshal.ThrowExceptionForHR(Vol().SetMute(m, Guid.Empty)); }
}
public class AicwBroadcast {
  [DllImport("user32.dll", CharSet = CharSet.Unicode)]
  static extern IntPtr SendMessageTimeout(IntPtr h, uint msg, UIntPtr w, string l, uint flags, uint timeout, out UIntPtr r);
  public static void ThemeChanged() { UIntPtr r; SendMessageTimeout((IntPtr)0xffff, 0x1A, UIntPtr.Zero, "ImmersiveColorSet", 2, 3000, out r); }
}
'@
if (-not ('AicwAudio' -as [type])) { Add-Type -TypeDefinition $aicwAudio }
$themeKey = 'HKCU:\Software\Microsoft\Windows\CurrentVersion\Themes\Personalize'
function Get-AicwTheme {
  $p = Get-ItemProperty -Path $themeKey -ErrorAction SilentlyContinue
  [ordered]@{
    apps = $(if ($p -and $p.AppsUseLightTheme -eq 0) { 'dark' } else { 'light' })
    system = $(if ($p -and $p.SystemUsesLightTheme -eq 0) { 'dark' } else { 'light' })
  }
}
function Get-AicwBrightness {
  $b = Get-CimInstance -Namespace root/WMI -ClassName WmiMonitorBrightness -ErrorAction SilentlyContinue | Select-Object -First 1
  if ($b) { [int]$b.CurrentBrightness } else { $null }
}
function Get-AicwPlan {
  $s = (powercfg /getactivescheme) -join ' '
  if ($s -match '\(([^)]+)\)') { $Matches[1] } else { $null }
}
"#;

const GET_PS: &str = r#"
$o = [ordered]@{}
$o.theme = Get-AicwTheme
try { $o.volume = [AicwAudio]::GetVolume(); $o.muted = [AicwAudio]::GetMute() } catch { $o.volume = $null; $o.muted = $null; $o.audio_note = 'no default speaker found' }
$o.brightness = Get-AicwBrightness
if ($o.brightness -eq $null) { $o.brightness_note = 'brightness can only be set on built-in laptop screens' }
try {
  $bat = Get-CimInstance Win32_Battery -ErrorAction Stop | Select-Object -First 1
  if ($bat) { $o.battery = [ordered]@{ percent = [int]$bat.EstimatedChargeRemaining; plugged_in = ($bat.BatteryStatus -ne 1) } } else { $o.battery = $null }
} catch { $o.battery = $null }
try { $o.power_plan = Get-AicwPlan } catch { $o.power_plan = $null }
try {
  $w = netsh wlan show interfaces 2>$null
  $state = ($w | Select-String '^\s*State\s*:\s*(.+)$' | Select-Object -First 1)
  $ssid = ($w | Select-String '^\s*SSID\s*:\s*(.+)$' | Select-Object -First 1)
  $sig = ($w | Select-String '^\s*Signal\s*:\s*(\d+)%' | Select-Object -First 1)
  if ($state) {
    $o.wifi = [ordered]@{
      connected = ($state.Matches[0].Groups[1].Value.Trim() -eq 'connected')
      network = $(if ($ssid) { $ssid.Matches[0].Groups[1].Value.Trim() } else { $null })
      signal_percent = $(if ($sig) { [int]$sig.Matches[0].Groups[1].Value } else { $null })
    }
  } else { $o.wifi = $null }
} catch { $o.wifi = $null }
$o | ConvertTo-Json -Compress -Depth 4
"#;

const SET_PS: &str = r#"
$setting = $env:AICW_SETTING
$r = [ordered]@{ setting = $setting }
switch ($setting) {
  'theme' {
    $r.previous = Get-AicwTheme
    $v = $(if ($env:AICW_DARK -eq '1') { 0 } else { 1 })
    if (-not (Test-Path $themeKey)) { New-Item -Path $themeKey -Force | Out-Null }
    if ($env:AICW_SCOPE -ne 'system') { Set-ItemProperty -Path $themeKey -Name AppsUseLightTheme -Value $v -Type DWord }
    if ($env:AICW_SCOPE -ne 'apps') { Set-ItemProperty -Path $themeKey -Name SystemUsesLightTheme -Value $v -Type DWord }
    [AicwBroadcast]::ThemeChanged()
    $r.now = Get-AicwTheme
  }
  'volume' {
    $cur = [AicwAudio]::GetVolume()
    $r.previous = $cur
    $target = $(if ($env:AICW_MODE -eq 'by') { [Math]::Max(0, [Math]::Min(100, $cur + [int]$env:AICW_LEVEL)) } else { [int]$env:AICW_LEVEL })
    [AicwAudio]::SetVolume($target)
    if ($target -gt 0 -and [AicwAudio]::GetMute()) { [AicwAudio]::SetMute($false); $r.unmuted = $true }
    $r.now = [AicwAudio]::GetVolume()
  }
  'mute' {
    $r.previous = [AicwAudio]::GetMute()
    [AicwAudio]::SetMute($env:AICW_MUTE -eq '1')
    $r.now = [AicwAudio]::GetMute()
  }
  'brightness' {
    $cur = Get-AicwBrightness
    if ($cur -eq $null) { throw 'AICW_NO_BRIGHTNESS' }
    $r.previous = $cur
    $target = $(if ($env:AICW_MODE -eq 'by') { [Math]::Max(0, [Math]::Min(100, $cur + [int]$env:AICW_LEVEL)) } else { [int]$env:AICW_LEVEL })
    $m = Get-CimInstance -Namespace root/WMI -ClassName WmiMonitorBrightnessMethods | Select-Object -First 1
    Invoke-CimMethod -InputObject $m -MethodName WmiSetBrightness -Arguments @{ Timeout = [uint32]1; Brightness = [byte]$target } | Out-Null
    Start-Sleep -Milliseconds 400
    $r.now = Get-AicwBrightness
  }
  'power_plan' {
    $r.previous = Get-AicwPlan
    $alias = $(switch ($env:AICW_PLAN) { 'balanced' { 'SCHEME_BALANCED' } 'power_saver' { 'SCHEME_MAX' } 'high_performance' { 'SCHEME_MIN' } })
    $ok = $false
    try { powercfg /setactive $alias 2>&1 | Out-Null; $ok = ($LASTEXITCODE -eq 0) } catch { $ok = $false }
    if (-not $ok) { throw 'AICW_NO_PLAN' }
    $r.now = Get-AicwPlan
  }
  default { throw 'AICW_UNKNOWN_SETTING' }
}
$r | ConvertTo-Json -Compress -Depth 4
"#;

fn friendly(e: String) -> String {
    if e.contains("AICW_NO_BRIGHTNESS") {
        "Brightness can't be set on this display (Windows only controls built-in laptop screens; use the monitor's own buttons).".into()
    } else if e.contains("AICW_NO_PLAN") {
        "That power plan isn't available on this PC (many new laptops only have Balanced; use the power mode slider in Settings > System > Power).".into()
    } else if e.contains("0x80070490") || e.contains("Element not found") {
        "No default speaker/headphones were found, so the volume can't be changed.".into()
    } else {
        e
    }
}

// ---------------------------------------------------------------
// benchmark mock
// ---------------------------------------------------------------

fn mock_path() -> Option<String> {
    std::env::var("AICOWORKER_SETTINGS_MOCK").ok().filter(|p| !p.trim().is_empty())
}

pub fn mock_default() -> Value {
    json!({
        "theme": { "apps": "light", "system": "light" },
        "volume": 70, "muted": false, "brightness": 80,
        "battery": { "percent": 64, "plugged_in": false },
        "power_plan": "Balanced",
        "wifi": { "connected": true, "network": "HomeNet", "signal_percent": 82 }
    })
}

fn mock_load(p: &str) -> Value {
    std::fs::read_to_string(p).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_else(mock_default)
}

fn plan_name(id: &str) -> &'static str {
    match id {
        "power_saver" => "Power saver",
        "high_performance" => "High performance",
        _ => "Balanced",
    }
}

/// Applies a change to a settings object (the mock state). Pure: unit-tested.
pub fn apply_to_state(state: &mut Value, c: &Change) -> Result<ChangeResult, String> {
    let obj: &mut Map<String, Value> = state.as_object_mut().ok_or("bad state")?;
    let (setting, previous, now, note) = match c {
        Change::Theme { dark, scope } => {
            let prev = obj.get("theme").cloned().unwrap_or(json!({ "apps": "light", "system": "light" }));
            let mut t = prev.clone();
            let v = json!(if *dark { "dark" } else { "light" });
            if *scope != "system" {
                t["apps"] = v.clone();
            }
            if *scope != "apps" {
                t["system"] = v;
            }
            obj.insert("theme".into(), t.clone());
            ("theme", prev, t, None)
        }
        Change::Volume(l) => {
            let cur = obj.get("volume").and_then(|v| v.as_i64()).ok_or("No default speaker/headphones were found, so the volume can't be changed.")?;
            let target = apply_level(cur, *l);
            obj.insert("volume".into(), json!(target));
            let unmute = target > 0 && obj.get("muted").and_then(|m| m.as_bool()) == Some(true);
            if unmute {
                obj.insert("muted".into(), json!(false));
            }
            ("volume", json!(cur), json!(target), unmute.then(|| "Sound was muted; it has been unmuted.".to_string()))
        }
        Change::Mute(m) => {
            let prev = obj.get("muted").cloned().unwrap_or(json!(false));
            obj.insert("muted".into(), json!(m));
            ("mute", prev, json!(m), None)
        }
        Change::Brightness(l) => {
            let cur = obj.get("brightness").and_then(|v| v.as_i64()).ok_or_else(|| friendly("AICW_NO_BRIGHTNESS".into()))?;
            let target = apply_level(cur, *l);
            obj.insert("brightness".into(), json!(target));
            ("brightness", json!(cur), json!(target), None)
        }
        Change::PowerPlan(id) => {
            let prev = obj.get("power_plan").cloned().unwrap_or(Value::Null);
            obj.insert("power_plan".into(), json!(plan_name(id)));
            ("power_plan", prev, json!(plan_name(id)), None)
        }
    };
    Ok(ChangeResult { setting: setting.into(), previous, now, note })
}

// ---------------------------------------------------------------
// entry points
// ---------------------------------------------------------------

pub fn get_settings() -> Result<Value, String> {
    if let Some(p) = mock_path() {
        let mut v = mock_load(&p);
        v["source"] = json!("mock (benchmark)");
        return Ok(v);
    }
    run_ps_json_for(&format!("{}{}", AUDIO_CS, GET_PS), &[], PS_TIMEOUT_SECS).map_err(friendly)
}

pub fn change_setting(c: &Change) -> Result<ChangeResult, String> {
    if let Some(p) = mock_path() {
        let mut state = mock_load(&p);
        let r = apply_to_state(&mut state, c)?;
        std::fs::write(&p, serde_json::to_string_pretty(&state).unwrap_or_default()).map_err(|e| format!("mock write failed: {}", e))?;
        return Ok(r);
    }
    let mut env: Vec<(&str, String)> = Vec::new();
    let lvl = |env: &mut Vec<(&str, String)>, l: &Level| match l {
        Level::To(x) => {
            env.push(("AICW_MODE", "to".into()));
            env.push(("AICW_LEVEL", x.to_string()));
        }
        Level::By(d) => {
            env.push(("AICW_MODE", "by".into()));
            env.push(("AICW_LEVEL", d.to_string()));
        }
    };
    match c {
        Change::Theme { dark, scope } => {
            env.push(("AICW_SETTING", "theme".into()));
            env.push(("AICW_DARK", if *dark { "1" } else { "0" }.into()));
            env.push(("AICW_SCOPE", scope.to_string()));
        }
        Change::Volume(l) => {
            env.push(("AICW_SETTING", "volume".into()));
            lvl(&mut env, l);
        }
        Change::Mute(m) => {
            env.push(("AICW_SETTING", "mute".into()));
            env.push(("AICW_MUTE", if *m { "1" } else { "0" }.into()));
        }
        Change::Brightness(l) => {
            env.push(("AICW_SETTING", "brightness".into()));
            lvl(&mut env, l);
        }
        Change::PowerPlan(id) => {
            env.push(("AICW_SETTING", "power_plan".into()));
            env.push(("AICW_PLAN", id.to_string()));
        }
    }
    let v = run_ps_json_for(&format!("{}{}", AUDIO_CS, SET_PS), &env, PS_TIMEOUT_SECS).map_err(friendly)?;
    Ok(ChangeResult {
        setting: v.get("setting").and_then(|s| s.as_str()).unwrap_or("").to_string(),
        previous: v.get("previous").cloned().unwrap_or(Value::Null),
        now: v.get("now").cloned().unwrap_or(Value::Null),
        note: v.get("unmuted").and_then(|u| u.as_bool()).filter(|u| *u).map(|_| "Sound was muted; it has been unmuted.".to_string()),
    })
}

/// One line for the audit log / confirmation text.
pub fn describe(c: &Change) -> String {
    let lv = |l: &Level| match l {
        Level::To(x) => format!("{}%", x),
        Level::By(d) => format!("{:+}", d),
    };
    match c {
        Change::Theme { dark, scope } => format!("theme -> {} ({})", if *dark { "dark" } else { "light" }, scope),
        Change::Volume(l) => format!("volume -> {}", lv(l)),
        Change::Mute(m) => format!("mute -> {}", m),
        Change::Brightness(l) => format!("brightness -> {}", lv(l)),
        Change::PowerPlan(id) => format!("power plan -> {}", plan_name(id)),
    }
}

// ---------------------------------------------------------------
// Tests: `cargo test win_settings`
// ---------------------------------------------------------------
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn win_settings_arguments_are_checked() {
        let p = |v: Value| parse_change(&v);
        assert_eq!(p(json!({"setting":"theme","value":"Dark"})).unwrap(), Change::Theme { dark: true, scope: "both" });
        assert_eq!(p(json!({"setting":"theme","value":"light","scope":"apps"})).unwrap(), Change::Theme { dark: false, scope: "apps" });
        assert_eq!(p(json!({"setting":"dark mode","value":true})).unwrap(), Change::Theme { dark: true, scope: "both" });
        assert_eq!(p(json!({"setting":"dark_mode","value":"off"})).unwrap(), Change::Theme { dark: false, scope: "both" });
        assert_eq!(p(json!({"setting":"volume","value":25})).unwrap(), Change::Volume(Level::To(25)));
        assert_eq!(p(json!({"setting":"volume","value":"30%"})).unwrap(), Change::Volume(Level::To(30)));
        assert_eq!(p(json!({"setting":"volume","value":"+10"})).unwrap(), Change::Volume(Level::By(10)));
        assert_eq!(p(json!({"setting":"brightness","value":"-20"})).unwrap(), Change::Brightness(Level::By(-20)));
        assert_eq!(p(json!({"setting":"mute","value":"true"})).unwrap(), Change::Mute(true));
        assert_eq!(p(json!({"setting":"unmute"})).unwrap(), Change::Mute(false));
        assert_eq!(p(json!({"setting":"power plan","value":"Power saver"})).unwrap(), Change::PowerPlan("power_saver"));
        for bad in [
            json!({"setting":"volume","value":150}),
            json!({"setting":"volume","value":"-0"}),
            json!({"setting":"volume","value":"loud"}),
            json!({"setting":"theme","value":"blue"}),
            json!({"setting":"theme","value":"dark","scope":"desktop"}),
            json!({"setting":"power_plan","value":"turbo"}),
            json!({"value":"dark"}),
        ] {
            assert!(p(bad.clone()).is_err(), "{} should be refused", bad);
        }
        for blocked in ["firewall", "defender", "wifi", "bluetooth", "registry", "uac"] {
            let e = p(json!({"setting": blocked, "value": "off"})).unwrap_err();
            assert!(e.contains("can't be changed") && e.contains("firewall"), "{}", e);
        }
    }

    #[test]
    fn win_settings_changes_report_before_and_after() {
        let mut s = mock_default();
        let r = apply_to_state(&mut s, &Change::Theme { dark: true, scope: "apps" }).unwrap();
        assert_eq!((r.previous["apps"].as_str(), r.now["apps"].as_str(), r.now["system"].as_str()), (Some("light"), Some("dark"), Some("light")));
        let r = apply_to_state(&mut s, &Change::Volume(Level::By(40))).unwrap();
        assert_eq!((r.previous.as_i64(), r.now.as_i64()), (Some(70), Some(100)), "steps are clamped to 100");
        apply_to_state(&mut s, &Change::Mute(true)).unwrap();
        let r = apply_to_state(&mut s, &Change::Volume(Level::To(25))).unwrap();
        assert!(r.note.unwrap().contains("unmuted") && s["muted"] == json!(false));
        let r = apply_to_state(&mut s, &Change::Brightness(Level::By(-100))).unwrap();
        assert_eq!(r.now.as_i64(), Some(0));
        let r = apply_to_state(&mut s, &Change::PowerPlan("high_performance")).unwrap();
        assert_eq!((r.previous.as_str(), r.now.as_str()), (Some("Balanced"), Some("High performance")));
        // a desktop PC without a laptop screen: brightness can't be set
        s.as_object_mut().unwrap().insert("brightness".into(), Value::Null);
        assert!(apply_to_state(&mut s, &Change::Brightness(Level::To(50))).unwrap_err().contains("laptop"));
        assert_eq!(describe(&Change::Volume(Level::By(-10))), "volume -> -10");
    }

    #[test]
    fn win_settings_security_commands_through_the_shell_need_approval() {
        // change_setting refuses these; the shell route must stay privileged
        use crate::permission::PermissionTier;
        use crate::tools::command_classifier::classify_command_risk;
        for c in [
            "netsh advfirewall set allprofiles state off",
            "Set-MpPreference -DisableRealtimeMonitoring $true",
            "powershell -Command \"Set-MpPreference -DisableRealtimeMonitoring $true\"",
            "sc stop WinDefend",
            "reg add \"HKLM\\SOFTWARE\\Policies\\Microsoft\\Windows Defender\" /v DisableAntiSpyware /t REG_DWORD /d 1 /f",
            "Set-NetFirewallProfile -Enabled False",
            "pwsh -c Set-NetFirewallProfile -Enabled False",
            "netsh wlan disconnect",
        ] {
            assert!(matches!(classify_command_risk(c), PermissionTier::Privileged), "must be privileged: {}", c);
        }
    }

    #[test]
    fn win_settings_scripts_take_values_only_from_env() {
        // scripts are joined with format!("{}{}", ..) as ARGUMENTS, never used as
        // format strings, and no model value is ever spliced into them
        for s in [AUDIO_CS, GET_PS, SET_PS] {
            assert!(!s.contains("AICW_VALUE") && !s.contains("$args"), "values come only from named env vars");
        }
        assert!(SET_PS.contains("$env:AICW_LEVEL") && SET_PS.contains("$env:AICW_PLAN") && SET_PS.contains("$env:AICW_DARK"));
        // only the theme key of the registry is ever written
        assert_eq!(SET_PS.matches("Set-ItemProperty").count(), 2);
        assert!(!SET_PS.contains("Remove-Item") && !SET_PS.contains("Invoke-Expression") && !SET_PS.contains("iex "));
    }
}
