/*
File: src/launcher/pages/mod.rs

Purpose:
Launcher page module tree.

Main responsibilities:
- expose shared page shell/animation helpers;
- register concrete launcher pages rendered inside the animated page stack;
- register the settings page's System registration tab (Windows and Linux only: the OS
  records it shows exist there alone);
- register the settings page's System info tab (native only: its probes and the local AI
  runtimes it reports do not exist on web);
- register the settings page's Python dependencies tab (native only: the installer it drives
  does not exist on web);
- register the environment-job composition (`env_maintenance`) and the shared install console
  (`install_console`) used by the settings tabs that change the Python environment, and the
  Python console session (`python_console`) that runs as one such job, with its shell's
  process tree (`shell_tree`) (native only).
*/

pub mod base;
// Environment jobs (slot + backend maintenance lease) and their install console; native only,
// like the installer they drive.
#[cfg(not(target_arch = "wasm32"))]
pub(crate) mod env_maintenance;
pub mod export_page;
pub mod import_page;
#[cfg(not(target_arch = "wasm32"))]
pub(crate) mod install_console;
pub mod open_page;
// The Python environment console's session (an environment job for as long as its shell runs);
// native only: there is no OS shell on web.
#[cfg(not(target_arch = "wasm32"))]
pub(crate) mod python_console;
// The console shell as the root of its own process tree (unix process group / Windows job).
#[cfg(not(target_arch = "wasm32"))]
pub(crate) mod shell_tree;
// The Python dependencies tab drives the installer's scan and repair; native only, like it.
#[cfg(not(target_arch = "wasm32"))]
pub(crate) mod python_deps;
pub mod settings_page;
#[cfg(not(target_arch = "wasm32"))]
pub(crate) mod system_info;
#[cfg(any(target_os = "windows", target_os = "linux"))]
pub mod system_registration;
