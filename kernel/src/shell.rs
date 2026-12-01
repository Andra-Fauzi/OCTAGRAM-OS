//! Small interactive shell for the framebuffer terminal and RAM VFS.

use alloc::format;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use spin::Mutex;

use crate::drivers::keyboard;
use crate::fs::{FsError, Metadata, NodeType, Vfs};
use crate::storage::{
    block::{self, BlockDevice, BlockDeviceRef},
    ext2::Ext2,
    fat32::Fat32,
    file_disk::FileDisk,
    partition::{self, LINUX_FILESYSTEM_GUID, PartitionDevice},
};

const MAX_COMMAND_LENGTH: usize = 256;
const MAX_FILE_OPERATION: usize = 64 * 1024;
const MAX_TOOLCHAIN_FILE: usize = 4 * 1024 * 1024;
// `cp` streams in this many bytes at a time; large enough that a multi-megabyte
// kernel is a handful of writes, small enough to fit the kernel heap.
const COPY_CHUNK: usize = 1024 * 1024;
const MAX_EDITOR_FILE: usize = 256 * 1024;
const MAX_EDITOR_SEARCH: usize = 64;
// `/toolchain/bin` is the staging directory for a native compiler toolchain
// (rustc, cargo, LLD). It is searched last so a guest-installed toolchain never
// shadows the programs shipped in the image.
const DEFAULT_PROGRAM_PATH: &[&str] = &["/bin", "/usr/bin", "/usr/local/bin", "/toolchain/bin"];

// Track mounts created by the shell so mkfs commands cannot format an active volume.
static MOUNTED_BLOCK_DEVICES: Mutex<Vec<(String, String)>> = Mutex::new(Vec::new());

pub async fn run(terminal: usize) {
    crate::terminal::set_output_terminal(terminal);
    crate::println!("OCTAGRAM-OS shell (tty{})", terminal);
    let mut current_dir = String::from("/");
    let mut program_path = DEFAULT_PROGRAM_PATH
        .iter()
        .map(|path| String::from(*path))
        .collect::<Vec<_>>();
    let mut environment = alloc::vec![String::from(
        "PATH=/bin:/usr/bin:/usr/local/bin:/toolchain/bin"
    )];
    let mut current_user = String::from("octagram");
    print_prompt(&current_user, &current_dir);
    let mut line = String::new();

    loop {
        let event = keyboard::next_event_for(terminal).await;
        crate::terminal::set_output_terminal(terminal);
        let keyboard::KeyEvent::Character(character) = event else {
            continue;
        };
        match character {
            '\n' | '\r' => {
                crate::print!("\n");
                execute(
                    &line,
                    &mut current_dir,
                    &mut program_path,
                    &mut environment,
                    &mut current_user,
                    terminal,
                )
                .await;
                crate::terminal::set_output_terminal(terminal);
                line.clear();
                print_prompt(&current_user, &current_dir);
            }
            '\u{8}' | '\u{7f}' => {
                if line.pop().is_some() {
                    crate::terminal::terminal_backspace();
                }
            }
            '\t' => {
                if line.len() < MAX_COMMAND_LENGTH {
                    line.push(' ');
                    crate::print!(" ");
                }
            }
            character if !character.is_control() && line.len() < MAX_COMMAND_LENGTH => {
                line.push(character);
                crate::print!("{character}");
            }
            _ => {}
        }
    }
}

fn print_prompt(current_user: &str, current_dir: &str) {
    crate::print!("{current_user}:{current_dir} $ ");
}

async fn execute(
    line: &str,
    current_dir: &mut String,
    program_path: &mut Vec<String>,
    environment: &mut Vec<String>,
    current_user: &mut String,
    terminal: usize,
) {
    let line = line.trim_start();
    if has_unquoted_operator(line) {
        execute_text_pipeline(line, current_dir);
        return;
    }
    let mut parts = line.splitn(2, char::is_whitespace);
    let command = parts.next().unwrap_or("");
    let arguments = parts.next().unwrap_or("").trim();
    if command.is_empty() {
        return;
    }

    match command {
        "help" => print_help(arguments),
        "clear" => crate::terminal::terminal_clear(),
        "pwd" => crate::println!("{current_dir}"),
        "path" => print_program_path(program_path),
        "export" => set_environment(current_dir, arguments, program_path, environment),
        "cd" => change_directory(current_dir, arguments),
        "echo" => echo_command(current_dir, arguments),
        "ls" => list_directory(current_dir, arguments),
        "cat" => show_file(current_dir, arguments),
        "head" => show_line_selection(current_dir, arguments, false),
        "tail" => show_line_selection(current_dir, arguments, true),
        "wc" => count_file_text(current_dir, arguments),
        "grep" => search_file_text(current_dir, arguments),
        "touch" => create_node(current_dir, arguments, false),
        "mkdir" => create_node(current_dir, arguments, true),
        "ln" => create_symlink(current_dir, arguments),
        "rm" => remove_node(current_dir, arguments),
        "chmod" => change_permissions(current_dir, arguments),
        "stat" => show_metadata(current_dir, arguments),
        "cp" => copy_file(current_dir, arguments),
        "mv" => move_node(current_dir, arguments),
        "edit" => edit_file(current_dir, arguments, terminal).await,
        "date" => show_date(),
        "shutdown" => shutdown(),
        "reboot" => reboot(),
        "devices" => list_block_devices(),
        "installer" => crate::installer::run(arguments),
        "savelog" => save_log(current_dir, arguments),
        "lsdev" => list_kernel_devices(),
        "drivers" => list_kernel_drivers(),
        "net" => run_network_command(arguments),
        "ping" => run_ping_command(arguments),
        "dns" => run_dns_command(arguments),
        "http" | "curl" => run_http_command(arguments),
        "mount" => mount_device(current_dir, arguments),
        "umount" => unmount_device(current_dir, arguments),
        "df" => list_mounts(),
        "persist" => configure_persistent_home(current_dir, arguments),
        "apps" => list_apps(),
        "pkg" => manage_package(current_dir, arguments),
        "login" => login_user(arguments, current_user, terminal).await,
        "passwd" => change_password(arguments, current_user, terminal).await,
        "whoami" => crate::println!("{current_user}"),
        "session" => crate::println!("session user={current_user} tty=tty{terminal}"),
        "sched" => show_scheduler_status(),
        "mkfs.fat" => format_fat32_device(arguments),
        "mkfs.ext2" => format_ext2_device(arguments),
        "mkimage" => run_mkimage_command(arguments),
        "selfupdate" => run_selfupdate_command(arguments),
        "as" => run_toolchain_command("as", current_dir, arguments),
        "ld" => run_toolchain_command("ld", current_dir, arguments),
        "cc" => run_toolchain_command("cc", current_dir, arguments),
        "tcc" => run_external_program(
            current_dir,
            "tcc",
            arguments,
            program_path,
            environment,
            terminal,
        ),
        "run" => run_program(current_dir, arguments, environment, terminal),
        "runp" => run_parallel_programs(current_dir, arguments, environment, terminal),
        _ => run_external_program(
            current_dir,
            command,
            arguments,
            program_path,
            environment,
            terminal,
        ),
    }
}

/// Tampilkan status semua task terjadwal; baris `WATCHDOG` berarti umur tunggu
/// proses runnable melewati ambang anti-starvasi.
fn show_scheduler_status() {
    let entries = crate::elf::scheduler_status();
    if entries.is_empty() {
        crate::println!("sched: no user processes");
        return;
    }
    crate::println!("  PID  TID   NICE POLICY  RTPRI  AGE   CPUms  CPU%  WAITms  STATE");
    for entry in entries {
        let policy = match entry.policy {
            1 => "fifo",
            2 => "rr",
            _ => "other",
        };
        let state = if entry.exited {
            "exited"
        } else if entry.waiting {
            "waiting"
        } else {
            "runnable"
        };
        let watchdog = if crate::elf::scheduler_watchdog_tripped(entry.age)
            || crate::elf::scheduler_watchdog_tripped_wall_clock(entry.wait_milliseconds)
        {
            " WATCHDOG"
        } else {
            ""
        };
        let kind = if entry.is_thread { " t" } else { "" };
        crate::println!(
            "{:>5} {:>4} {:>6} {:>6} {:>5} {:>4} {:>7} {:>5} {:>7}  {}{}{}",
            entry.pid,
            entry.tid,
            entry.priority,
            policy,
            entry.rt_priority,
            entry.age,
            entry.cpu_milliseconds,
            entry.cpu_percent,
            entry.wait_milliseconds,
            state,
            kind,
            watchdog
        );
    }
}

const HELP_ENTRIES: &[&str] = &[
    "help [page]            show shell help (e.g. help 1, help 2)",
    "clear                  clear the screen",
    "savelog <path>         save the kernel log to a file (e.g. /mnt/LOG.TXT)",
    "pwd                    show the current directory",
    "path                   show executable search directories",
    "export NAME=value      set an environment variable",
    "cd [path]              change directory (default: /)",
    "ls [path]              list a directory",
    "cat <path>             print a UTF-8 file",
    "head [-n count] <file> print the first lines of a text file",
    "tail [-n count] <file> print the last lines of a text file",
    "wc <file>              count lines, words, and bytes",
    "grep [-n] <text> <file> search literal text in a file",
    "touch <path>           create a file or update its modification time",
    "mkdir <path>           create a directory",
    "ln -s <target> <link>  create a symbolic link",
    "rm <path>              remove an empty file or directory",
    "chmod <mode> <path>    set RAMFS permissions (e.g. +x, 755)",
    "stat <path>            show file metadata",
    "cp <source> <target>   copy a file",
    "mv <source> <target>   rename or move a file or directory",
    "edit <path>            edit a UTF-8 file (Ctrl+S save, Ctrl+Q quit, Ctrl+F find)",
    "<command> | <command>  pipeline for cat/head/tail/wc/grep/echo",
    "<command> > | >> <file>  redirect text command output into a file",
    "date                   show date and time from the RTC",
    "shutdown               power off using ACPI",
    "reboot                 reset using the ACPI reset register",
    "sched                  show scheduler priorities, aging, and watchdog flags",
    "devices                list detected storage devices",
    "lsdev                  list bus devices and bound drivers",
    "drivers                list registered kernel drivers",
    "net status|dhcp        inspect interface or request an IPv4 lease",
    "net tcp <host> <port> <text> send TCP payload and print response",
    "net udp <IP> <port> <text> send one UDP datagram",
    "dns <hostname>         resolve domain name to IPv4",
    "http <url>             make HTTP GET request (curl also works)",
    "ping <IPv4 | host>     send an ICMP echo request",
    "installer [list] | <sata|usb-device> INSTALL-OCTAGRAM-ERASE  install OCTAGRAM to SATA or USB",
    "mount <device> <path> [fat32|ext2]  mount a filesystem read-write",
    "umount <path>          unmount a filesystem",
    "df                     list mounted filesystem roots",
    "persist <mount>        prepare /home/octagram on a mounted filesystem",
    "apps                   list native apps under /apps",
    "pkg list|info|add|update|remove|verify  manage native packages",
    "login [octagram|root]  start a local shell session",
    "passwd [user]          set a password in /etc/shadow",
    "whoami                 show current session user",
    "session                show current session",
    "mkfs.fat <device> --yes  format a FAT32 superfloppy (erases data)",
    "mkfs.ext2 <device|diskpN> --yes  format EXT2 on a disk or GPT Linux partition",
    "as <input.s> -o <out.o> assemble supported x86_64 source",
    "ld <input.o> -o <out.elf> link a native toolchain or ELF64 relocatable object",
    "cc <input.c> -o <out.elf> compile the kernel C subset",
    "tcc <input.c> [options] compile C with native TinyCC",
    "tcc <input.c> [-o <out.elf>] compile C with TinyCC",
    "cargo plan|build|check|metadata  run the native Cargo driver",
    "echo <text>            print text",
    "run <path>             run a static x86_64 ELF",
    "runp <elf> <elf>...    run multiple ELFs with timer preemption",
    "<program>              run a program found in PATH",
];

const HELP_PAGE_SIZE: usize = 12;

fn print_help(arguments: &str) {
    let total_pages = (HELP_ENTRIES.len() + HELP_PAGE_SIZE - 1) / HELP_PAGE_SIZE;
    let page = if arguments.is_empty() {
        1
    } else {
        match arguments.parse::<usize>() {
            Ok(p) if p >= 1 && p <= total_pages => p,
            _ => {
                crate::println!("help: invalid page (available: 1..{total_pages})");
                return;
            }
        }
    };

    crate::println!("Commands (page {page}/{total_pages}):");
    let start = (page - 1) * HELP_PAGE_SIZE;
    let end = (start + HELP_PAGE_SIZE).min(HELP_ENTRIES.len());
    for &entry in &HELP_ENTRIES[start..end] {
        crate::println!("  {entry}");
    }
    if page < total_pages {
        crate::println!("Use 'help {}' to see next page.", page + 1);
    }
}

fn show_date() {
    match crate::drivers::rtc::read() {
        Ok(time) => crate::println!(
            "{:04}-{:02}-{:02} {:02}:{:02}:{:02}",
            time.year,
            time.month,
            time.day,
            time.hour,
            time.minute,
            time.second
        ),
        Err(error) => crate::println!("date: RTC read failed: {error:?}"),
    }
}

fn shutdown() {
    crate::println!("shutdown: requesting ACPI power-off");
    if let Err(error) = crate::drivers::acpi::power_off() {
        crate::println!("shutdown: power-off failed: {error:?}");
    }
}

fn reboot() {
    crate::println!("reboot: requesting ACPI reset");
    if let Err(error) = crate::drivers::acpi::reboot() {
        crate::println!("reboot: reset failed: {error:?}");
    }
}

fn run_network_command(arguments: &str) {
    match arguments.split_whitespace().next() {
        None | Some("status") => crate::network::print_status(),
        Some("dhcp") => {
            if let Err(error) = crate::network::start_dhcp() {
                crate::println!("net dhcp: {error}");
            }
        }
        Some("dns") => {
            let mut parts = arguments.split_whitespace();
            let _ = parts.next();
            run_dns_command(parts.next().unwrap_or(""));
        }
        Some("tcp") => run_network_tcp_command(arguments),
        Some("udp") => run_network_udp_command(arguments),
        Some("wifi") => run_wifi_command(arguments),
        Some(_) => crate::println!(
            "usage: net [status|dhcp|dns <host>|tcp <IPv4|host> <port> <text>|udp <IPv4> <port> <text>|wifi <scan|connect <ssid>>]"
        ),
    }
}

fn run_wifi_command(arguments: &str) {
    if !crate::drivers::qca9377::QCA9377_ENABLED {
        crate::println!(
            "net wifi: the QCA9377 driver is disabled in this build; use USB tethering (RNDIS/CDC-NCM) instead"
        );
        return;
    }
    let mut parts = arguments.split_whitespace();
    let _ = parts.next(); // "wifi"
    match parts.next() {
        None | Some("help") => {
            crate::println!("wifi subcommands:");
            crate::println!("  net wifi scan              - scan all 2.4 GHz channels");
            crate::println!("  net wifi connect <ssid>    - connect to AP by SSID");
            crate::println!("  net wifi status            - show current link state");
            crate::println!(
                "  net wifi bmi               - re-run BMI and dump host-interest words"
            );
            crate::println!(
                "  net wifi retry             - restart the driver after a failed bring-up"
            );
        }
        Some("retry") => {
            if crate::drivers::qca9377::is_initialized() {
                crate::println!("net wifi retry: the QCA9377 link is already up");
            } else if crate::drivers::qca9377::request_restart() {
                crate::println!(
                    "net wifi retry: the driver will restart the WLAN device from the idle loop"
                );
            } else {
                crate::println!("net wifi retry: no Qualcomm Atheros WLAN function found");
            }
        }
        Some("bmi") => {
            if let Err(error) = unsafe { crate::drivers::qca9377::run_bmi_diagnostics() } {
                crate::println!("net wifi bmi: {error}");
            }
        }
        Some("status") => {
            crate::network::print_status();
        }
        Some("scan") => {
            crate::println!("Starting WiFi scan on 2.4 GHz channels...");
            crate::network::wifi_scan();
        }
        Some("connect") => {
            let ssid = parts.next().unwrap_or("").trim();
            if ssid.is_empty() {
                crate::println!("usage: net wifi connect <ssid>");
                return;
            }
            crate::println!("Connecting to SSID: {}", ssid);
            crate::network::wifi_connect(ssid);
        }
        Some(sub) => {
            crate::println!(
                "net wifi: unknown subcommand '{sub}'. Try: scan, connect, status, bmi, retry"
            );
        }
    }
}

fn run_network_udp_command(arguments: &str) {
    let mut fields = arguments.split_whitespace();
    let _ = fields.next();
    let (Some(address), Some(port)) = (fields.next(), fields.next()) else {
        crate::println!("usage: net udp <IPv4> <port> <text>");
        return;
    };
    let payload = fields.collect::<Vec<_>>().join(" ");
    if payload.is_empty() {
        crate::println!("usage: net udp <IPv4> <port> <text>");
        return;
    }
    let Some(address) = parse_ipv4_address(address) else {
        crate::println!("net udp: invalid IPv4 address");
        return;
    };
    let Ok(port) = port.parse::<u16>() else {
        crate::println!("net udp: invalid port");
        return;
    };
    match crate::network::send_udp_ipv4(address, 49152, port, payload.as_bytes()) {
        Ok(()) => crate::println!("UDP datagram sent ({} bytes)", payload.len()),
        Err(error) => crate::println!("net udp: {error}"),
    }
}

fn run_network_tcp_command(arguments: &str) {
    let mut fields = arguments.split_whitespace();
    let _ = fields.next(); // "tcp"
    let (Some(target), Some(port)) = (fields.next(), fields.next()) else {
        crate::println!("usage: net tcp <IPv4|hostname> <port> <text>");
        return;
    };
    let payload = fields.collect::<Vec<_>>().join(" ");
    if payload.is_empty() {
        crate::println!("usage: net tcp <IPv4|hostname> <port> <text>");
        return;
    }
    let Ok(port) = port.parse::<u16>() else {
        crate::println!("net tcp: invalid port");
        return;
    };

    let ip = match parse_ipv4_address(target) {
        Some(ip) => ip,
        None => match crate::network::dns_resolve(target) {
            Ok(ip) => ip,
            Err(e) => {
                crate::println!("net tcp: cannot resolve '{target}': {e}");
                return;
            }
        },
    };

    crate::println!(
        "Connecting to {}.{}.{}.{}:{}...",
        ip[0],
        ip[1],
        ip[2],
        ip[3],
        port
    );
    match crate::network::tcp_exchange(ip, port, payload.as_bytes(), 5000) {
        Ok(resp) => {
            if resp.is_empty() {
                crate::println!(
                    "TCP: sent {} bytes, connection closed without response",
                    payload.len()
                );
            } else {
                crate::println!("TCP response ({} bytes):", resp.len());
                if let Ok(text) = core::str::from_utf8(&resp) {
                    crate::println!("{text}");
                } else {
                    crate::println!("<binary response: {} bytes>", resp.len());
                }
            }
        }
        Err(err) => crate::println!("net tcp: {err}"),
    }
}

fn run_dns_command(arguments: &str) {
    let hostname = arguments.trim();
    if hostname.is_empty() {
        crate::println!("usage: dns <hostname>");
        return;
    }
    match crate::network::dns_resolve(hostname) {
        Ok(ip) => {
            crate::println!(
                "{hostname} has address {}.{}.{}.{}",
                ip[0],
                ip[1],
                ip[2],
                ip[3]
            );
        }
        Err(err) => {
            crate::println!("dns: cannot resolve '{hostname}': {err}");
        }
    }
}

fn run_http_command(arguments: &str) {
    let url = arguments.trim();
    if url.is_empty() {
        crate::println!("usage: http <URL> (or curl <URL>)");
        return;
    }
    crate::println!("Fetching {url}...");
    match crate::network::http_get(url) {
        Ok(resp) => {
            crate::println!("HTTP Status: {}", resp.status_code);
            for (k, v) in &resp.headers {
                crate::println!("{k}: {v}");
            }
            crate::println!("");
            crate::println!("{}", resp.body_str());
        }
        Err(err) => crate::println!("http error: {err}"),
    }
}

fn run_ping_command(arguments: &str) {
    let target = arguments.trim();
    if target.is_empty() {
        crate::println!("usage: ping <IPv4 address | hostname>");
        return;
    }
    let ip = match parse_ipv4_address(target) {
        Some(ip) => ip,
        None => match crate::network::dns_resolve(target) {
            Ok(ip) => ip,
            Err(e) => {
                crate::println!("ping: cannot resolve '{target}': {e}");
                return;
            }
        },
    };
    if let Err(error) = crate::network::ping(ip) {
        crate::println!("ping: {error}");
    }
}

fn parse_ipv4_address(value: &str) -> Option<[u8; 4]> {
    let mut octets = [0u8; 4];
    let mut parts = value.split('.');
    for octet in &mut octets {
        *octet = parts.next()?.parse().ok()?;
    }
    parts.next().is_none().then_some(octets)
}

fn change_directory(current_dir: &mut String, arguments: &str) {
    let path = if arguments.is_empty() {
        String::from("/")
    } else {
        let Some(path) = path_argument(current_dir, arguments) else {
            crate::println!("cd: invalid path");
            return;
        };
        path
    };

    match with_vfs(|vfs| vfs.metadata(&path)) {
        Ok(metadata) if metadata.node_type == NodeType::Directory => *current_dir = path,
        Ok(_) => crate::println!("cd: {path}: not a directory"),
        Err(error) => print_fs_error("cd", &path, error),
    }
}

fn list_directory(current_dir: &str, arguments: &str) {
    let path = match path_argument(current_dir, arguments) {
        Some(path) => path,
        None if arguments.is_empty() => String::from(current_dir),
        None => {
            crate::println!("ls: invalid path");
            return;
        }
    };
    match with_vfs(|vfs| vfs.read_dir(&path)) {
        Ok(entries) => {
            for entry in entries {
                let suffix = if entry.metadata.node_type == NodeType::Directory {
                    "/"
                } else if entry.metadata.node_type == NodeType::Symlink {
                    "@"
                } else {
                    ""
                };
                crate::println!("{}{}", entry.name, suffix);
            }
        }
        Err(error) => print_fs_error("ls", &path, error),
    }
}

/// Save everything printed since boot to a file, for example on a USB stick:
/// `mount usb0 /mnt`, `savelog /mnt/LOG.TXT`, `umount /mnt`.
fn save_log(current_dir: &str, arguments: &str) {
    let Some(path) = path_argument(current_dir, arguments) else {
        crate::println!("usage: savelog <path>   (example: savelog /mnt/LOG.TXT)");
        return;
    };
    // Snapshot first: printing or writing while the log lock is held would
    // deadlock, and the file write must not be part of what is being saved.
    let data = crate::klog::snapshot();
    let result = with_vfs(|vfs| -> Result<usize, FsError> {
        match vfs.metadata(&path) {
            Ok(_) => vfs.truncate(&path, 0)?,
            Err(FsError::NotFound) => vfs.create_file(&path)?,
            Err(error) => return Err(error),
        }
        let mut offset = 0;
        while offset < data.len() {
            let end = (offset + 4096).min(data.len());
            let written = vfs.write(&path, offset, &data[offset..end])?;
            if written == 0 {
                return Err(FsError::IoError);
            }
            offset += written;
        }
        Ok(offset)
    });
    match result {
        Ok(bytes) => crate::println!(
            "savelog: wrote {bytes} bytes to {path} (run umount before removing the USB stick)"
        ),
        Err(error) => print_fs_error("savelog", &path, error),
    }
}

/// `echo text`, `echo text > file` (truncate) and `echo text >> file` (append).
fn echo_command(current_dir: &str, arguments: &str) {
    let Some(position) = arguments.find('>') else {
        crate::println!("{arguments}");
        return;
    };
    let append = arguments[position + 1..].starts_with('>');
    let redirect_len = if append { 2 } else { 1 };
    let target = arguments[position + redirect_len..].trim();
    let mut text = arguments[..position].trim();
    for quote in ['"', '\''] {
        if text.len() >= 2 && text.starts_with(quote) && text.ends_with(quote) {
            text = &text[1..text.len() - 1];
            break;
        }
    }
    let Some(path) = path_argument(current_dir, target) else {
        crate::println!("usage: echo <text> [> | >>] <path>");
        return;
    };
    let mut line = String::new();
    if line.try_reserve(text.len() + 1).is_err() {
        print_fs_error("echo", &path, FsError::NoSpace);
        return;
    }
    line.push_str(text);
    line.push('\n');
    if let Err(error) = write_text_output(&path, &line, append) {
        print_fs_error("echo", &path, error);
    }
}

fn write_text_output(path: &str, text: &str, append: bool) -> Result<(), FsError> {
    with_vfs(|vfs| {
        let offset = match vfs.metadata(path) {
            Ok(metadata) if metadata.node_type == NodeType::File => {
                if append {
                    metadata.len
                } else {
                    vfs.truncate(path, 0)?;
                    0
                }
            }
            Ok(_) => return Err(FsError::IsDirectory),
            Err(FsError::NotFound) => {
                vfs.create_file(path)?;
                0
            }
            Err(error) => return Err(error),
        };
        if !text.is_empty() && vfs.write(path, offset, text.as_bytes())? != text.len() {
            return Err(FsError::NoSpace);
        }
        Ok(())
    })
}

/// True when the line contains an unquoted `|` or `>` operator, which means it
/// must be handled by the pipeline/redirection path instead of the command
/// dispatcher.
fn has_unquoted_operator(line: &str) -> bool {
    let mut quote: Option<char> = None;
    let mut escaped = false;
    for character in line.chars() {
        if escaped {
            escaped = false;
            continue;
        }
        match character {
            '\\' if quote != Some('\'') => escaped = true,
            '\'' | '"' => {
                if quote == Some(character) {
                    quote = None;
                } else if quote.is_none() {
                    quote = Some(character);
                }
            }
            '|' | '>' if quote.is_none() => return true,
            _ => {}
        }
    }
    false
}

/// Split a shell line into pipeline stages, honoring single and double quotes.
/// Returns None when a quote or escape is left open or a stage is empty.
fn split_shell_pipeline(line: &str) -> Option<Vec<String>> {
    let mut stages = Vec::new();
    let mut current = String::new();
    let mut quote: Option<char> = None;
    let mut escaped = false;
    for character in line.chars() {
        if escaped {
            current.push(character);
            escaped = false;
            continue;
        }
        match character {
            '\\' if quote != Some('\'') => {
                current.push(character);
                escaped = true;
            }
            '\'' | '"' => {
                if quote == Some(character) {
                    quote = None;
                } else if quote.is_none() {
                    quote = Some(character);
                }
                current.push(character);
            }
            '|' if quote.is_none() => {
                if current.trim().is_empty() {
                    return None;
                }
                stages.push(String::from(current.trim()));
                current.clear();
            }
            _ => current.push(character),
        }
    }
    if quote.is_some() || escaped || current.trim().is_empty() {
        return None;
    }
    stages.push(String::from(current.trim()));
    Some(stages)
}

/// Split `command > file` / `command >> file` at the last unquoted `>`.
/// Returns None when the redirection has no target file name.
fn split_output_redirection(stage: &str) -> Option<(String, Option<(bool, String)>)> {
    let mut quote: Option<char> = None;
    let mut escaped = false;
    let mut operator: Option<(usize, usize)> = None;
    let characters = stage.char_indices().collect::<Vec<_>>();
    for (position, (index, character)) in characters.iter().enumerate() {
        if escaped {
            escaped = false;
            continue;
        }
        match character {
            '\\' if quote != Some('\'') => escaped = true,
            '\'' | '"' => {
                if quote == Some(*character) {
                    quote = None;
                } else if quote.is_none() {
                    quote = Some(*character);
                }
            }
            '>' if quote.is_none() => {
                // The second character of `>>` is part of the same operator.
                if operator.is_some_and(|(previous, length)| length == 2 && *index == previous + 1)
                {
                    continue;
                }
                let append = characters
                    .get(position + 1)
                    .is_some_and(|(_, next)| *next == '>');
                operator = Some((*index, if append { 2 } else { 1 }));
            }
            _ => {}
        }
    }
    let Some((index, length)) = operator else {
        return Some((String::from(stage.trim()), None));
    };
    let command = String::from(stage[..index].trim());
    let target = String::from(stage[index + length..].trim());
    if command.is_empty() || target.is_empty() {
        return None;
    }
    Some((command, Some((length == 2, target))))
}

/// Run `a | b | c > file` for the text commands the build workflow needs.
fn execute_text_pipeline(line: &str, current_dir: &str) {
    let Some(stages) = split_shell_pipeline(line) else {
        crate::println!("shell: unmatched quote, escape, or empty pipeline stage");
        return;
    };
    let last_stage = stages.len() - 1;
    let mut input: Option<String> = None;
    let mut redirect: Option<(bool, String)> = None;
    for (index, stage) in stages.iter().enumerate() {
        let Some((command, stage_redirect)) = split_output_redirection(stage) else {
            crate::println!("shell: redirection needs a command and a target file");
            return;
        };
        if stage_redirect.is_some() {
            if index != last_stage {
                crate::println!("shell: output redirection is only supported on the last stage");
                return;
            }
            redirect = stage_redirect;
        }
        match text_stage_output(current_dir, &command, input.as_deref()) {
            Ok(output) => input = Some(output),
            Err(message) => {
                crate::println!("{message}");
                return;
            }
        }
    }
    let output = input.unwrap_or_default();
    match redirect {
        Some((append, target)) => {
            let Some(path) = resolve_path(current_dir, &target) else {
                crate::println!("shell: invalid redirection path");
                return;
            };
            if let Err(error) = write_text_output(&path, &output, append) {
                print_fs_error("shell", &path, error);
            }
        }
        None => crate::print!("{output}"),
    }
}

fn parse_pipeline_line_count(words: &[String]) -> Result<usize, ()> {
    match words {
        [] => Ok(10),
        [option, count] if option == "-n" => count.parse::<usize>().map_err(|_| ()),
        _ => Err(()),
    }
}

fn read_text_output(command: &str, path: &str) -> Result<String, String> {
    match with_vfs(|vfs| read_file(vfs, path)) {
        Ok(bytes) => String::from_utf8(bytes)
            .map_err(|_| alloc::format!("{command}: {path}: file is not valid UTF-8")),
        Err(error) => Err(alloc::format!("{command}: {path}: {error:?}")),
    }
}

/// Produce the stdout text of one pipeline stage. `input` is the previous
/// stage's output, or None for the first stage.
fn text_stage_output(
    current_dir: &str,
    stage: &str,
    input: Option<&str>,
) -> Result<String, String> {
    let stage = stage.trim_start();
    let mut parts = stage.splitn(2, char::is_whitespace);
    let command = parts.next().unwrap_or("");
    let arguments = parts.next().unwrap_or("").trim();
    match command {
        "" => Err(String::from("shell: empty pipeline stage")),
        "echo" => {
            let mut text = arguments;
            for quote in ['"', '\''] {
                if text.len() >= 2 && text.starts_with(quote) && text.ends_with(quote) {
                    text = &text[1..text.len() - 1];
                    break;
                }
            }
            Ok(alloc::format!("{text}\n"))
        }
        "cat" => match input {
            Some(input) => Ok(String::from(input)),
            None => {
                let words = split_shell_words(arguments)
                    .map_err(|_| String::from("cat: unmatched quote or escape"))?;
                if words.len() != 1 {
                    return Err(String::from("usage: cat <path>"));
                }
                let path = resolve_path(current_dir, &words[0])
                    .ok_or_else(|| String::from("cat: invalid path"))?;
                read_text_output("cat", &path)
            }
        },
        "head" | "tail" => {
            let words = split_shell_words(arguments)
                .map_err(|_| alloc::format!("{command}: unmatched quote or escape"))?;
            let (count, text) = match input {
                Some(input) => (
                    parse_pipeline_line_count(&words).map_err(|_| {
                        alloc::format!("usage: {command} [-n count] (reading pipeline input)")
                    })?,
                    String::from(input),
                ),
                None => {
                    let (count, file) = parse_line_selection_arguments(&words)
                        .map_err(|_| alloc::format!("usage: {command} [-n count] <file>"))?;
                    let path = resolve_path(current_dir, file)
                        .ok_or_else(|| alloc::format!("{command}: invalid path"))?;
                    (count, read_text_output(command, &path)?)
                }
            };
            let line_count = text.lines().count();
            let range = selected_line_range(line_count, count, command == "tail");
            let mut output = String::new();
            for line in text.lines().skip(range.start).take(range.len()) {
                output.push_str(line);
                output.push('\n');
            }
            Ok(output)
        }
        "wc" => {
            let words = split_shell_words(arguments)
                .map_err(|_| String::from("wc: unmatched quote or escape"))?;
            let text = match input {
                Some(input) => {
                    if !words.is_empty() {
                        return Err(String::from("usage: wc (reading pipeline input)"));
                    }
                    String::from(input)
                }
                None => {
                    if words.len() != 1 {
                        return Err(String::from("usage: wc <file>"));
                    }
                    let path = resolve_path(current_dir, &words[0])
                        .ok_or_else(|| String::from("wc: invalid path"))?;
                    read_text_output("wc", &path)?
                }
            };
            let (lines, words, bytes) = text_counts(&text);
            Ok(alloc::format!("{lines} {words} {bytes}\n"))
        }
        "grep" => {
            let words = split_shell_words(arguments)
                .map_err(|_| String::from("grep: unmatched quote or escape"))?;
            let (show_line_numbers, pattern, text) = match input {
                Some(input) => {
                    let (show_line_numbers, pattern_index) =
                        if words.first().is_some_and(|word| word == "-n") {
                            (true, 1)
                        } else {
                            (false, 0)
                        };
                    if words.len() != pattern_index + 1 {
                        return Err(String::from(
                            "usage: grep [-n] <text> (reading pipeline input)",
                        ));
                    }
                    (
                        show_line_numbers,
                        String::from(words[pattern_index].as_str()),
                        String::from(input),
                    )
                }
                None => {
                    let (show_line_numbers, pattern, file) = parse_grep_arguments(&words)
                        .map_err(|_| String::from("usage: grep [-n] <text> <file>"))?;
                    let path = resolve_path(current_dir, file)
                        .ok_or_else(|| String::from("grep: invalid path"))?;
                    (
                        show_line_numbers,
                        String::from(pattern),
                        read_text_output("grep", &path)?,
                    )
                }
            };
            let mut output = String::new();
            for (index, line) in matching_lines(&text, &pattern) {
                if show_line_numbers {
                    output.push_str(&alloc::format!("{}:{line}\n", index + 1));
                } else {
                    output.push_str(line);
                    output.push('\n');
                }
            }
            Ok(output)
        }
        _ => Err(alloc::format!(
            "shell: '{command}' is not supported in a pipeline (cat, head, tail, wc, grep, echo)"
        )),
    }
}

fn show_file(current_dir: &str, arguments: &str) {
    let Some(path) = path_argument(current_dir, arguments) else {
        crate::println!("usage: cat <path>");
        return;
    };
    match with_vfs(|vfs| read_file(vfs, &path)) {
        Ok(bytes) => match core::str::from_utf8(&bytes) {
            Ok(text) => {
                crate::print!("{text}");
                if !text.is_empty() && !text.ends_with('\n') {
                    crate::print!("\n");
                }
            }
            Err(_) => crate::println!("cat: {path}: file is not valid UTF-8"),
        },
        Err(error) => print_fs_error("cat", &path, error),
    }
}

fn show_line_selection(current_dir: &str, arguments: &str, from_end: bool) {
    let command = if from_end { "tail" } else { "head" };
    let words = match split_shell_words(arguments) {
        Ok(words) => words,
        Err(()) => {
            crate::println!("{command}: unmatched quote or escape");
            return;
        }
    };
    let (count, path_word) = match parse_line_selection_arguments(&words) {
        Ok(arguments) => arguments,
        Err(()) => {
            crate::println!("usage: {command} [-n count] <file>");
            return;
        }
    };
    let Some(path) = resolve_path(current_dir, path_word) else {
        crate::println!("{command}: invalid path");
        return;
    };
    let Some(text) = read_text_file(command, &path) else {
        return;
    };
    let line_count = text.lines().count();
    let range = selected_line_range(line_count, count, from_end);
    for line in text.lines().skip(range.start).take(range.len()) {
        crate::println!("{line}");
    }
}

fn count_file_text(current_dir: &str, arguments: &str) {
    let words = match split_shell_words(arguments) {
        Ok(words) if words.len() == 1 => words,
        Ok(_) => {
            crate::println!("usage: wc <file>");
            return;
        }
        Err(()) => {
            crate::println!("wc: unmatched quote or escape");
            return;
        }
    };
    let Some(path) = resolve_path(current_dir, &words[0]) else {
        crate::println!("wc: invalid path");
        return;
    };
    let Some(text) = read_text_file("wc", &path) else {
        return;
    };
    let (lines, words, bytes) = text_counts(&text);
    crate::println!("{lines} {words} {bytes} {path}");
}

fn search_file_text(current_dir: &str, arguments: &str) {
    let words = match split_shell_words(arguments) {
        Ok(words) => words,
        Err(()) => {
            crate::println!("grep: unmatched quote or escape");
            return;
        }
    };
    let (show_line_numbers, pattern, file) = match parse_grep_arguments(&words) {
        Ok(arguments) => arguments,
        Err(()) => {
            crate::println!("usage: grep [-n] <text> <file>");
            return;
        }
    };
    let Some(path) = resolve_path(current_dir, file) else {
        crate::println!("grep: invalid path");
        return;
    };
    let Some(text) = read_text_file("grep", &path) else {
        return;
    };
    for (index, line) in matching_lines(&text, pattern) {
        if show_line_numbers {
            crate::println!("{}:{line}", index + 1);
        } else {
            crate::println!("{line}");
        }
    }
}

fn parse_line_selection_arguments(words: &[String]) -> Result<(usize, &str), ()> {
    match words {
        [path] => Ok((10, path)),
        [option, count, path] if option == "-n" => {
            Ok((count.parse::<usize>().map_err(|_| ())?, path))
        }
        _ => Err(()),
    }
}

fn parse_grep_arguments(words: &[String]) -> Result<(bool, &str, &str), ()> {
    let (show_line_numbers, pattern_index) = if words.first().is_some_and(|word| word == "-n") {
        (true, 1)
    } else {
        (false, 0)
    };
    if words.len() != pattern_index + 2 {
        return Err(());
    }
    Ok((
        show_line_numbers,
        &words[pattern_index],
        &words[pattern_index + 1],
    ))
}

fn matching_lines<'a>(text: &'a str, pattern: &'a str) -> impl Iterator<Item = (usize, &'a str)> {
    text.lines()
        .enumerate()
        .filter(move |(_, line)| line.contains(pattern))
}

fn read_text_file(command: &str, path: &str) -> Option<String> {
    match with_vfs(|vfs| read_file(vfs, path)) {
        Ok(bytes) => match String::from_utf8(bytes) {
            Ok(text) => Some(text),
            Err(_) => {
                crate::println!("{command}: {path}: file is not valid UTF-8");
                None
            }
        },
        Err(error) => {
            print_fs_error(command, path, error);
            None
        }
    }
}

fn selected_line_range(line_count: usize, count: usize, from_end: bool) -> core::ops::Range<usize> {
    if from_end {
        line_count.saturating_sub(count)..line_count
    } else {
        0..line_count.min(count)
    }
}

fn text_counts(text: &str) -> (usize, usize, usize) {
    let lines = text.bytes().filter(|byte| *byte == b'\n').count();
    let words = text.split_whitespace().count();
    (lines, words, text.len())
}

fn create_node(current_dir: &str, arguments: &str, directory: bool) {
    let command = if directory { "mkdir" } else { "touch" };
    let Some(path) = path_argument(current_dir, arguments) else {
        crate::println!("usage: {command} <path>");
        return;
    };
    let result = with_vfs(|vfs| {
        if directory {
            vfs.create_dir(&path)
        } else {
            match vfs.metadata(&path) {
                Ok(metadata) if metadata.node_type == NodeType::File => {
                    // Preserve contents while updating the filesystem mtime.
                    vfs.truncate(&path, metadata.len)
                }
                Ok(_) => Err(FsError::IsDirectory),
                Err(FsError::NotFound) => vfs.create_file(&path),
                Err(error) => Err(error),
            }
        }
    });
    match result {
        Ok(()) => {}
        Err(error) => print_fs_error(command, &path, error),
    }
}

fn create_symlink(current_dir: &str, arguments: &str) {
    let mut parts = arguments.split_whitespace();
    let (Some("-s"), Some(target), Some(link), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        crate::println!("usage: ln -s <target> <link>");
        return;
    };
    let Some(link_path) = resolve_path(current_dir, link) else {
        crate::println!("ln: invalid link path");
        return;
    };
    match with_vfs(|vfs| vfs.symlink(target, &link_path)) {
        Ok(()) => {}
        Err(error) => crate::println!("ln: {link_path}: {error:?}"),
    }
}

fn remove_node(current_dir: &str, arguments: &str) {
    let Some(path) = path_argument(current_dir, arguments) else {
        crate::println!("usage: rm <path>");
        return;
    };
    match with_vfs(|vfs| vfs.remove(&path)) {
        Ok(()) => {}
        Err(error) => print_fs_error("rm", &path, error),
    }
}

fn change_permissions(current_dir: &str, arguments: &str) {
    let mut parts = arguments.split_whitespace();
    let (Some(mode), Some(path), None) = (parts.next(), parts.next(), parts.next()) else {
        crate::println!("usage: chmod <mode> <path>");
        return;
    };
    let Some(path) = resolve_path(current_dir, path) else {
        crate::println!("chmod: invalid path");
        return;
    };
    let result = with_vfs(|vfs| {
        let metadata = vfs.metadata(&path)?;
        let permissions = match mode {
            "+x" => metadata.permissions | 0o111,
            "-x" => metadata.permissions & !0o111,
            _ => u16::from_str_radix(mode, 8)
                .ok()
                .filter(|permissions| permissions & !0o777 == 0)
                .ok_or(FsError::InvalidData)?,
        };
        vfs.set_permissions(&path, permissions)
    });
    match result {
        Ok(()) => {}
        Err(error) => print_fs_error("chmod", &path, error),
    }
}

fn show_metadata(current_dir: &str, arguments: &str) {
    let Some(path) = path_argument(current_dir, arguments) else {
        crate::println!("usage: stat <path>");
        return;
    };
    match with_vfs(|vfs| vfs.metadata(&path)) {
        Ok(metadata) => print_metadata(&path, metadata),
        Err(error) => print_fs_error("stat", &path, error),
    }
}

fn copy_file(current_dir: &str, arguments: &str) {
    let mut paths = arguments.split_whitespace();
    let (Some(source), Some(target)) = (paths.next(), paths.next()) else {
        crate::println!("usage: cp <source> <target>");
        return;
    };
    if paths.next().is_some() {
        crate::println!("usage: cp <source> <target>");
        return;
    }
    let (Some(source), Some(target)) = (
        resolve_path(current_dir, source),
        resolve_path(current_dir, target),
    ) else {
        crate::println!("cp: invalid path");
        return;
    };

    match with_vfs(|vfs| copy_stream(vfs, &source, &target)) {
        Ok(()) => {}
        Err(error) => crate::println!("cp: {source} -> {target}: {error:?}"),
    }
}

/// Copy a file in fixed-size chunks so `cp` is not limited by kernel heap size.
///
/// A kernel with the embedded userland is far larger than the 4 MiB helper
/// limit (and larger than a sensible single heap allocation), so reading the
/// whole source into a `Vec` cannot work. Streaming also lets a built kernel be
/// written to a FAT32 ESP that is only reachable through the VFS.
fn copy_stream(vfs: &mut Vfs, source: &str, target: &str) -> Result<(), FsError> {
    let metadata = vfs.metadata(source)?;
    if metadata.node_type != NodeType::File {
        return Err(FsError::IsDirectory);
    }
    // Overwriting has to replace the file, not create it: both filesystems
    // refuse a name that already exists, and a shorter copy over a longer file
    // would otherwise leave the old tail behind.
    match vfs.metadata(target) {
        Ok(existing) => {
            if existing.node_type == NodeType::Directory {
                return Err(FsError::IsDirectory);
            }
            vfs.remove(target)?;
        }
        Err(FsError::NotFound) => {}
        Err(error) => return Err(error),
    }
    vfs.create_file(target)?;
    let result = (|| -> Result<(), FsError> {
        let mut buffer = alloc::vec![0u8; COPY_CHUNK];
        let mut offset = 0usize;
        while offset < metadata.len {
            let want = core::cmp::min(COPY_CHUNK, metadata.len - offset);
            let read = vfs.read(source, offset, &mut buffer[..want])?;
            if read == 0 {
                return Err(FsError::NoSpace);
            }
            let mut written = 0usize;
            while written < read {
                let count = vfs.write(target, offset + written, &buffer[written..read])?;
                if count == 0 {
                    return Err(FsError::NoSpace);
                }
                written += count;
            }
            offset += read;
        }
        Ok(())
    })();
    if result.is_err() {
        let _ = vfs.remove(target);
    }
    result
}

fn move_node(current_dir: &str, arguments: &str) {
    let mut paths = arguments.split_whitespace();
    let (Some(source), Some(target), None) = (paths.next(), paths.next(), paths.next()) else {
        crate::println!("usage: mv <source> <target>");
        return;
    };
    let (Some(source), Some(target)) = (
        resolve_path(current_dir, source),
        resolve_path(current_dir, target),
    ) else {
        crate::println!("mv: invalid path");
        return;
    };
    match with_vfs(|vfs| vfs.rename(&source, &target)) {
        Ok(()) => {}
        Err(error) => crate::println!("mv: {source} -> {target}: {error:?}"),
    }
}

fn run_program(current_dir: &str, arguments: &str, environment: &[String], terminal: usize) {
    let words = match split_shell_words(arguments) {
        Ok(words) if !words.is_empty() => words,
        _ => {
            crate::println!("usage: run <path> [arguments...]");
            return;
        }
    };
    let Some(path) = resolve_path(current_dir, &words[0]) else {
        crate::println!("usage: run <path>");
        return;
    };
    let result = crate::elf::run_file_from_with_args_and_environment_on_terminal(
        &path,
        current_dir,
        &words,
        environment,
        terminal,
    );
    crate::terminal::set_output_terminal(terminal);
    match result {
        Ok(status) => crate::println!("program exited with status {status}"),
        Err(error) => crate::println!("run: {path}: {error:?}"),
    }
}

fn run_parallel_programs(
    current_dir: &str,
    arguments: &str,
    environment: &[String],
    terminal: usize,
) {
    let words = match split_shell_words(arguments) {
        Ok(words) if words.len() >= 2 => words,
        _ => {
            crate::println!("usage: runp <elf> <elf> [elf...]");
            return;
        }
    };
    let mut paths = Vec::new();
    if paths.try_reserve_exact(words.len()).is_err() {
        crate::println!("runp: out of memory");
        return;
    }
    for word in &words {
        let Some(path) = resolve_path(current_dir, word) else {
            crate::println!("runp: invalid path: {word}");
            return;
        };
        paths.push(path);
    }
    let result = crate::elf::run_files_parallel_from_with_environment_on_terminal(
        &paths,
        current_dir,
        environment,
        terminal,
    );
    crate::terminal::set_output_terminal(terminal);
    match result {
        Ok(statuses) => {
            for (index, status) in statuses.iter().enumerate() {
                crate::println!("runp: pid {} exited with status {status}", index + 1);
            }
        }
        Err(error) => crate::println!("runp: {error:?}"),
    }
}

fn print_program_path(program_path: &[String]) {
    crate::println!("{}", program_path.join(":"));
}

fn set_environment(
    current_dir: &str,
    arguments: &str,
    program_path: &mut Vec<String>,
    environment: &mut Vec<String>,
) {
    let words = match split_shell_words(arguments) {
        Ok(words) if words.len() == 1 => words,
        _ => {
            crate::println!("usage: export NAME=value");
            return;
        }
    };
    let Some((name, value)) = words[0].split_once('=') else {
        crate::println!("usage: export NAME=value");
        return;
    };
    if !crate::elf::valid_environment_key(name) {
        crate::println!("export: invalid variable name");
        return;
    }

    let mut normalized_paths = None;
    let mut normalized_value = String::new();
    if normalized_value.try_reserve(value.len()).is_err() {
        crate::println!("export: out of memory");
        return;
    }
    normalized_value.push_str(value);
    if name == "PATH" {
        let mut paths = Vec::new();
        for path in value.split(':').filter(|path| !path.is_empty()) {
            let Some(path) = resolve_path(current_dir, path) else {
                crate::println!("export: invalid PATH entry");
                return;
            };
            if !paths.contains(&path) {
                if paths.try_reserve(1).is_err() {
                    crate::println!("export: out of memory");
                    return;
                }
                paths.push(path);
            }
        }
        let value_length = paths
            .iter()
            .enumerate()
            .try_fold(0usize, |length, (index, path)| {
                length
                    .checked_add(path.len())
                    .and_then(|length| length.checked_add(usize::from(index != 0)))
            });
        let Some(value_length) = value_length else {
            crate::println!("export: value too long");
            return;
        };
        normalized_value.clear();
        if normalized_value.try_reserve(value_length).is_err() {
            crate::println!("export: out of memory");
            return;
        }
        for (index, path) in paths.iter().enumerate() {
            if index != 0 {
                normalized_value.push(':');
            }
            normalized_value.push_str(path);
        }
        normalized_paths = Some(paths);
    }

    let mut assignment = String::new();
    if assignment
        .try_reserve(name.len() + 1 + normalized_value.len())
        .is_err()
    {
        crate::println!("export: out of memory");
        return;
    }
    assignment.push_str(name);
    assignment.push('=');
    assignment.push_str(&normalized_value);
    let existing = environment.iter().position(|entry| {
        entry.starts_with(name) && entry.as_bytes().get(name.len()) == Some(&b'=')
    });
    if existing.is_none() && environment.try_reserve(1).is_err() {
        crate::println!("export: out of memory");
        return;
    }
    if let Some(existing) = existing {
        environment[existing] = assignment;
    } else {
        environment.push(assignment);
    }
    if let Some(paths) = normalized_paths {
        *program_path = paths;
    }
}

fn run_external_program(
    current_dir: &str,
    command: &str,
    arguments: &str,
    program_path: &[String],
    environment: &[String],
    terminal: usize,
) {
    let extra_arguments = match split_shell_words(arguments) {
        Ok(arguments) => arguments,
        Err(()) => {
            crate::println!("{command}: unmatched quote or escape");
            return;
        }
    };
    let Some(candidates) = program_candidates(current_dir, command, program_path) else {
        crate::println!("{command}: invalid path");
        return;
    };
    let mut argv = Vec::with_capacity(extra_arguments.len() + 1);
    argv.push(String::from(command));
    argv.extend(extra_arguments);
    let mut permission_denied = None;
    for path in candidates {
        match with_vfs(|vfs| vfs.metadata(&path)) {
            Ok(metadata)
                if metadata.node_type == NodeType::File && metadata.permissions & 0o111 != 0 =>
            {
                let result = crate::elf::run_file_from_with_args_and_environment_on_terminal(
                    &path,
                    current_dir,
                    &argv,
                    environment,
                    terminal,
                );
                crate::terminal::set_output_terminal(terminal);
                match result {
                    Ok(status) => crate::println!("program exited with status {status}"),
                    Err(error) => crate::println!("{command}: {error:?}"),
                }
                return;
            }
            Ok(metadata) if metadata.node_type == NodeType::File => {
                permission_denied = Some(path);
            }
            Ok(_) => {
                crate::println!("{command}: {path}: not an executable file");
                return;
            }
            Err(FsError::NotFound) => {}
            Err(error) => {
                print_fs_error(command, &path, error);
                return;
            }
        }
    }
    if let Some(path) = permission_denied {
        crate::println!("{command}: {path}: permission denied");
        return;
    }
    crate::println!("{command}: command not found");
}

fn split_shell_words(source: &str) -> Result<Vec<String>, ()> {
    let mut words = Vec::new();
    let mut word = String::new();
    let mut quote = None;
    let mut escaped = false;
    let mut word_started = false;

    for character in source.chars() {
        if escaped {
            word.push(character);
            escaped = false;
            word_started = true;
            continue;
        }
        if character == '\\' && quote != Some('\'') {
            escaped = true;
            word_started = true;
            continue;
        }
        if let Some(delimiter) = quote {
            if character == delimiter {
                quote = None;
            } else {
                word.push(character);
            }
            continue;
        }
        match character {
            '\'' | '"' => {
                quote = Some(character);
                word_started = true;
            }
            character if character.is_whitespace() => {
                if word_started {
                    words.push(core::mem::take(&mut word));
                    word_started = false;
                }
            }
            _ => {
                word.push(character);
                word_started = true;
            }
        }
    }

    if escaped || quote.is_some() {
        return Err(());
    }
    if word_started {
        words.push(word);
    }
    Ok(words)
}

fn program_candidates(
    current_dir: &str,
    command: &str,
    program_path: &[String],
) -> Option<Vec<String>> {
    if command.is_empty() {
        return None;
    }
    if command.contains('/') {
        return Some(alloc::vec![resolve_path(current_dir, command)?]);
    }
    Some(
        program_path
            .iter()
            .filter_map(|directory| resolve_path(directory, command))
            .collect(),
    )
}

fn list_block_devices() {
    let devices = block::list();
    if devices.is_empty() {
        crate::println!("no storage devices detected");
        return;
    }
    for device in devices {
        crate::println!(
            "{}  {} sectors ({} MiB)",
            device.name,
            device.sectors,
            device.sectors.saturating_mul(512) / (1024 * 1024)
        );
    }
}

fn list_kernel_devices() {
    let devices = crate::drivers::device_model::devices();
    if devices.is_empty() {
        crate::println!("no bus devices registered");
        return;
    }

    for device in devices {
        let driver = device.driver_name.unwrap_or("unbound");
        match device.key {
            crate::drivers::device_model::DeviceKey::Pci {
                bus,
                device,
                function,
            } => crate::println!(
                "pci {:02x}:{:02x}.{}  driver={}",
                bus,
                device,
                function,
                driver
            ),
            crate::drivers::device_model::DeviceKey::UsbInterface {
                controller,
                slot_id,
                interface_number,
            } => crate::println!(
                "usb {:?}#{} slot={} interface={}  driver={}",
                controller.kind,
                controller.instance,
                slot_id,
                interface_number,
                driver
            ),
        }
    }
}

fn split_partition_device_name(name: &str) -> Option<(&str, u32)> {
    let (disk_name, suffix) = name.rsplit_once('p')?;
    if disk_name.is_empty()
        || suffix.is_empty()
        || !suffix.bytes().all(|byte| byte.is_ascii_digit())
    {
        return None;
    }
    let partition_index = suffix.parse::<u32>().ok()?;
    (partition_index > 0).then_some((disk_name, partition_index))
}

/// Resolve `sata1p1`-style partition names to a partition view. Partition
/// devices are not registered at boot, so `mount` has to build the view from
/// the disk's current GPT; that also makes a partition created earlier in the
/// same session (for example by `mkimage`) mountable.
fn resolve_mount_device(name: &str) -> Option<BlockDeviceRef> {
    if let Some(device) = block::get(name) {
        return Some(device);
    }
    let (disk_name, partition_index) = split_partition_device_name(name)?;
    let disk = block::get(disk_name)?;
    let partition = partition::read_gpt_partitions(disk.as_ref())
        .ok()?
        .into_iter()
        .find(|partition| partition.index == partition_index)?;
    let view = PartitionDevice::new(
        disk,
        String::from(name),
        partition.first_lba,
        partition.sector_count(),
    )
    .ok()?;
    Some(Arc::new(view))
}

fn resolve_ext2_format_target(
    target_name: &str,
) -> Result<(BlockDeviceRef, BlockDeviceRef, String), String> {
    if let Some(disk) = block::get(target_name) {
        let mut mbr = [0u8; block::SECTOR_SIZE];
        disk.read_sectors(0, &mut mbr)
            .map_err(|error| format!("cannot inspect {target_name}: {error:?}"))?;

        let mut gpt_header = [0u8; block::SECTOR_SIZE];
        let has_gpt = if disk.sector_count() > 1 {
            disk.read_sectors(1, &mut gpt_header)
                .map_err(|error| format!("cannot inspect {target_name} GPT header: {error:?}"))?;
            &gpt_header[..8] == b"EFI PART"
        } else {
            false
        };
        if has_gpt || mbr[510..512] == [0x55, 0xAA] {
            return Err(format!(
                "{target_name} contains a partition table; choose a GPT Linux filesystem partition such as {target_name}p2"
            ));
        }
        return Ok((disk.clone(), disk, String::from(target_name)));
    }

    let Some((disk_name, partition_index)) = split_partition_device_name(target_name) else {
        return Err(format!(
            "storage device {target_name} not found (try devices)"
        ));
    };
    let disk =
        block::get(disk_name).ok_or_else(|| format!("parent disk {disk_name} was not found"))?;
    let partitions = partition::read_gpt_partitions(disk.as_ref())
        .map_err(|error| format!("cannot read GPT on {disk_name}: {error:?}"))?;
    let partition = partitions
        .into_iter()
        .find(|partition| partition.index == partition_index)
        .ok_or_else(|| format!("GPT partition {disk_name}p{partition_index} was not found"))?;
    if partition.type_guid != LINUX_FILESYSTEM_GUID {
        return Err(format!(
            "{target_name} is not marked as a GPT Linux filesystem partition; refusing to format it as EXT2"
        ));
    }

    let view = PartitionDevice::new(
        disk.clone(),
        String::from(target_name),
        partition.first_lba,
        partition.sector_count(),
    )
    .map_err(|error| format!("cannot create partition view for {target_name}: {error:?}"))?;
    let format_device: BlockDeviceRef = Arc::new(view);
    Ok((disk, format_device, String::from(disk_name)))
}

fn format_ext2_device(arguments: &str) {
    let mut parts = arguments.split_whitespace();
    let (Some(target_name), Some(confirmation), None) = (parts.next(), parts.next(), parts.next())
    else {
        crate::println!("usage: mkfs.ext2 <device|diskpN> --yes");
        crate::println!("examples: mkfs.ext2 usb0 --yes; mkfs.ext2 sata0p2 --yes");
        return;
    };
    if confirmation != "--yes" {
        crate::println!(
            "mkfs.ext2: formatting erases all data on the selected device or partition"
        );
        crate::println!("rerun with mkfs.ext2 {target_name} --yes to confirm");
        return;
    }

    let (disk, format_device, disk_name) = match resolve_ext2_format_target(target_name) {
        Ok(target) => target,
        Err(error) => {
            crate::println!("mkfs.ext2: {error}");
            return;
        }
    };

    if crate::fs::persistent_root_device().as_deref() == Some(disk_name.as_str()) {
        crate::println!("mkfs.ext2: refusing to format the disk that currently contains /");
        return;
    }
    if is_block_device_mounted(&disk_name) {
        crate::println!("mkfs.ext2: {disk_name} has a mounted filesystem; run umount first");
        return;
    }
    if let Err(error) = crate::installer::ensure_safe_format_target(disk.as_ref()) {
        crate::println!("mkfs.ext2: {error}");
        return;
    }

    let size_mib = format_device
        .sector_count()
        .saturating_mul(block::SECTOR_SIZE as u64)
        / (1024 * 1024);
    crate::println!("Formatting {target_name} as EXT2 ({size_mib} MiB, 4 KiB blocks)...");
    let mut last_reported_bytes = None;
    let result = Ext2::format_with_progress(format_device.as_ref(), |written, total| {
        // Keep redraws bounded even when formatting multi-terabyte filesystems.
        let report_interval = (total / 100).max(1024 * 1024);
        if let Some(last_reported) = last_reported_bytes
            && written.saturating_sub(last_reported) < report_interval
            && written < total
        {
            return;
        }
        last_reported_bytes = Some(written);

        crate::terminal::terminal_show_progress("EXT2", written, total);
    });

    // Move below the progress row before printing the result or any error.
    crate::println!("");
    match result {
        Ok(()) => crate::println!("Formatted {target_name} as EXT2"),
        Err(error) => crate::println!("mkfs.ext2: {target_name}: {error:?}"),
    }
}

fn format_fat32_device(arguments: &str) {
    let mut parts = arguments.split_whitespace();
    let (Some(device_name), Some(confirmation), None) = (parts.next(), parts.next(), parts.next())
    else {
        crate::println!("usage: mkfs.fat <device> --yes");
        return;
    };
    if confirmation != "--yes" {
        crate::println!("mkfs.fat: formatting erases existing filesystem data");
        crate::println!("rerun with `mkfs.fat {device_name} --yes` to confirm");
        return;
    }
    let Some(device) = block::get(device_name) else {
        crate::println!("mkfs.fat: storage device `{device_name}` not found (try `devices`)");
        return;
    };

    crate::println!("Formatting {device_name} as FAT32 superfloppy...");
    match Fat32::format(device.as_ref()) {
        Ok(()) => crate::println!("Formatted {device_name} as FAT32"),
        Err(error) => crate::println!("mkfs.fat: {device_name}: {error:?}"),
    }
}

/// Build a bootable image on a target disk from explicit boot assets.
///
/// Unlike `installer`, this does not use the Live install path: it writes the
/// GPT layout, formats both filesystems, copies the running kernel and UEFI
/// loader, records a SHA-256 manifest, and verifies the result by reading it
/// back before reporting success.
fn run_mkimage_command(arguments: &str) {
    let words = arguments.split_whitespace().collect::<Vec<_>>();
    if words.first().is_some_and(|word| *word == "file") {
        run_mkimage_file(&words);
        return;
    }
    let words = arguments.split_whitespace().collect::<Vec<_>>();
    let two_slots = words.len() == 3 && words[2] == "ab";
    let (Some(device_name), Some(confirmation)) = (words.first().copied(), words.get(1).copied())
    else {
        crate::println!("usage: mkimage <sata|usb-device> MKIMAGE-ERASE [ab]");
        crate::println!("       mkimage file <absolute-path.img> <size-mib> [ab]");
        crate::println!("Builds and verifies a bootable GPT/FAT32/EXT2 image.");
        return;
    };
    if words.len() != 2 && !two_slots {
        crate::println!("usage: mkimage <sata|usb-device> MKIMAGE-ERASE [ab]");
        crate::println!("       mkimage file <absolute-path.img> <size-mib> [ab]");
        return;
    }
    if confirmation != "MKIMAGE-ERASE" {
        crate::println!("mkimage: destructive confirmation is required");
        crate::println!("rerun with mkimage {device_name} MKIMAGE-ERASE");
        return;
    }
    if !block::is_install_target(device_name) {
        crate::println!(
            "mkimage: only internal SATA/AHCI (sataN) and USB mass-storage (usbN) devices are supported"
        );
        return;
    }
    if crate::fs::persistent_root_device().as_deref() == Some(device_name) {
        crate::println!("mkimage: refusing to overwrite the disk that currently contains /");
        return;
    }
    if is_block_device_mounted(device_name) {
        crate::println!("mkimage: {device_name} has a mounted filesystem; run umount first");
        return;
    }
    let Some(device) = block::get(device_name) else {
        crate::println!("mkimage: storage device `{device_name}` not found (try `devices`)");
        return;
    };
    if let Err(error) = crate::installer::ensure_safe_format_target(device.as_ref()) {
        crate::println!("mkimage: {error}");
        return;
    }
    let Some((kernel, bootloader)) = crate::installer::live_boot_files() else {
        crate::println!(
            "mkimage: Limine did not provide the running kernel and BOOTX64.EFI module"
        );
        return;
    };

    let assets = crate::image_builder::ImageAssets {
        kernel,
        bootloader,
        boot_config: include_bytes!("../../limine.conf"),
    };
    crate::println!(
        "Building native image on {device_name} ({} slot)...",
        if two_slots { "A/B" } else { "single" }
    );
    if two_slots {
        match crate::image_builder::build_ab_image(device, assets) {
            Ok(report) => {
                crate::println!("ESP: FAT32 at LBA {} ({} sectors)", report.esp_first_lba, report.esp_sectors);
                crate::println!("Root A: EXT2 at LBA {} ({} sectors)", report.root_a_first_lba, report.root_a_sectors);
                crate::println!("Root B: EXT2 at LBA {} ({} sectors)", report.root_b_first_lba, report.root_b_sectors);
                crate::println!("kernel sha256: {}", report.kernel_sha256);
                crate::println!("loader sha256: {}", report.bootloader_sha256);
                crate::println!("manifest sha256: {}", report.manifest_sha256);
                crate::println!("A/B image read-back verification passed: {device_name}");
            }
            Err(error) => crate::println!("mkimage: {error:?}"),
        }
    } else {
        match crate::image_builder::build_image(device, assets) {
            Ok(report) => {
                crate::println!("ESP: FAT32 at LBA {} ({} sectors)", report.esp_first_lba, report.esp_sectors);
                crate::println!("Root: EXT2 at LBA {} ({} sectors)", report.root_first_lba, report.root_sectors);
                crate::println!("kernel sha256: {}", report.kernel_sha256);
                crate::println!("loader sha256: {}", report.bootloader_sha256);
                crate::println!("manifest sha256: {}", report.manifest_sha256);
                crate::println!("Image read-back verification passed: {device_name}");
            }
            Err(error) => crate::println!("mkimage: {error:?}"),
        }
    }
}

/// Build a bootable image file instead of writing a physical disk.
///
/// The file is created fresh (never overwritten) and grows as the builder
/// writes sectors, so a produced image can be copied to USB or attached to a
/// VM without a destructive disk operation.
fn run_mkimage_file(words: &[&str]) {
    let two_slots = words.len() == 4 && words[3] == "ab";
    if words.len() != 3 && !two_slots {
        crate::println!("usage: mkimage file <absolute-path.img> <size-mib> [ab]");
        return;
    }
    let path = words[1];
    if !path.starts_with('/') {
        crate::println!("mkimage: image path must be absolute");
        return;
    }
    let Ok(size_mib) = words[2].parse::<u64>() else {
        crate::println!("mkimage: image size must be an integer number of MiB");
        return;
    };
    let sectors = size_mib.saturating_mul(1024 * 1024 / block::SECTOR_SIZE as u64);
    let minimum_mib = crate::image_builder::MIN_IMAGE_SECTORS * block::SECTOR_SIZE as u64
        / (1024 * 1024);
    if sectors < crate::image_builder::MIN_IMAGE_SECTORS {
        crate::println!("mkimage: image size must be at least {minimum_mib} MiB");
        return;
    }
    let disk = match FileDisk::create(path, sectors) {
        Ok(disk) => disk,
        Err(error) => {
            crate::println!("mkimage: cannot create {path}: {error:?}");
            return;
        }
    };
    let Some((kernel, bootloader)) = crate::installer::live_boot_files() else {
        crate::println!(
            "mkimage: Limine did not provide the running kernel and BOOTX64.EFI module"
        );
        return;
    };

    let assets = crate::image_builder::ImageAssets {
        kernel,
        bootloader,
        boot_config: include_bytes!("../../limine.conf"),
    };
    crate::println!(
        "Building native image file {path} ({size_mib} MiB, {} slot)...",
        if two_slots { "A/B" } else { "single" }
    );
    if two_slots {
        match crate::image_builder::build_ab_image(Arc::new(disk), assets) {
            Ok(report) => {
                crate::println!("ESP: FAT32 at LBA {} ({} sectors)", report.esp_first_lba, report.esp_sectors);
                crate::println!("Root A: EXT2 at LBA {} ({} sectors)", report.root_a_first_lba, report.root_a_sectors);
                crate::println!("Root B: EXT2 at LBA {} ({} sectors)", report.root_b_first_lba, report.root_b_sectors);
                crate::println!("kernel sha256: {}", report.kernel_sha256);
                crate::println!("loader sha256: {}", report.bootloader_sha256);
                crate::println!("manifest sha256: {}", report.manifest_sha256);
                crate::println!("A/B image read-back verification passed: {path}");
            }
            Err(error) => crate::println!("mkimage: {error:?}"),
        }
    } else {
        match crate::image_builder::build_image(Arc::new(disk), assets) {
            Ok(report) => {
                crate::println!("ESP: FAT32 at LBA {} ({} sectors)", report.esp_first_lba, report.esp_sectors);
                crate::println!("Root: EXT2 at LBA {} ({} sectors)", report.root_first_lba, report.root_sectors);
                crate::println!("kernel sha256: {}", report.kernel_sha256);
                crate::println!("loader sha256: {}", report.bootloader_sha256);
                crate::println!("manifest sha256: {}", report.manifest_sha256);
                crate::println!("Image read-back verification passed: {path}");
            }
            Err(error) => crate::println!("mkimage: {error:?}"),
        }
    }
}

fn run_selfupdate_command(arguments: &str) {
    match arguments.trim() {
        "" | "status" => match read_update_journal() {
            Ok(Some(journal)) => crate::println!("selfupdate: {}", journal.summary()),
            Ok(None) => crate::println!(
                "selfupdate: no journal at {} (run `selfupdate init`)",
                crate::selfupdate::JOURNAL_PATH
            ),
            Err(error) => crate::println!("selfupdate: {error:?}"),
        },
        "init" => {
            let journal = crate::selfupdate::UpdateJournal::new();
            match write_toolchain_file(
                crate::selfupdate::JOURNAL_PATH,
                &journal.to_bytes(),
                false,
            ) {
                Ok(()) => crate::println!(
                    "selfupdate: initialized {} ({})",
                    crate::selfupdate::JOURNAL_PATH,
                    journal.summary()
                ),
                Err(error) => crate::println!("selfupdate: {error:?}"),
            }
        }
        _ => {
            let mut parts = arguments.split_whitespace();
            match (parts.next(), parts.next(), parts.next()) {
                (Some("selection"), Some(slot), None) => run_selfupdate_selection(slot),
                _ => {
                    crate::println!("usage: selfupdate [status|init|selection <a|b>]");
                    crate::println!(
                        "Policy: install into the inactive slot, verify, then switch; failed boots roll back."
                    );
                }
            }
        }
    }
}

/// Point the bootloader at `slot` by rewriting the Limine configuration on the
/// EFI system partition of the disk that holds the persistent root.
fn run_selfupdate_selection(slot: &str) {
    let index = match slot {
        "a" | "A" => 1u8,
        "b" | "B" => 2u8,
        _ => {
            crate::println!("usage: selfupdate selection <a|b>");
            return;
        }
    };
    let Some(disk_name) = crate::fs::persistent_root_device() else {
        crate::println!("selfupdate: no persistent root; cannot locate the boot disk");
        return;
    };
    let Some(disk) = block::get(&disk_name) else {
        crate::println!("selfupdate: boot disk `{disk_name}` is not available");
        return;
    };
    let partitions = match partition::read_gpt_partitions(disk.as_ref()) {
        Ok(partitions) => partitions,
        Err(error) => {
            crate::println!("selfupdate: cannot read the partition table: {error:?}");
            return;
        }
    };
    let Some(esp) = partitions
        .iter()
        .find(|part| part.type_guid == partition::EFI_SYSTEM_PARTITION_GUID)
    else {
        crate::println!("selfupdate: no EFI system partition on {disk_name}");
        return;
    };
    let device: BlockDeviceRef = match PartitionDevice::new(
        disk.clone(),
        format!("{disk_name}p{}", esp.index),
        esp.first_lba,
        esp.sector_count(),
    ) {
        Ok(device) => Arc::new(device),
        Err(error) => {
            crate::println!("selfupdate: {error:?}");
            return;
        }
    };
    match crate::image_builder::update_boot_selection(device, index) {
        Ok(()) => crate::println!(
            "selfupdate: next boot uses slot {} (journal unchanged)",
            if index == 2 { "B" } else { "A" }
        ),
        Err(error) => crate::println!("selfupdate: {error:?}"),
    }
}

fn read_update_journal() -> Result<Option<crate::selfupdate::UpdateJournal>, FsError> {
    with_vfs(|vfs| match vfs.metadata(crate::selfupdate::JOURNAL_PATH) {
        Ok(metadata) if metadata.node_type == NodeType::File => {
            let bytes = read_file_limited(vfs, crate::selfupdate::JOURNAL_PATH, 128)?;
            crate::selfupdate::UpdateJournal::from_bytes(&bytes)
                .map(Some)
                .map_err(|_| FsError::InvalidData)
        }
        Ok(_) => Err(FsError::IsDirectory),
        Err(FsError::NotFound) => Ok(None),
        Err(error) => Err(error),
    })
}

fn list_kernel_drivers() {
    let drivers = crate::drivers::device_model::drivers();
    if drivers.is_empty() {
        crate::println!("no kernel drivers registered");
        return;
    }
    for driver in drivers {
        crate::println!("{driver}");
    }
}

fn mount_device(current_dir: &str, arguments: &str) {
    let mut parts = arguments.split_whitespace();
    let (Some(device_name), Some(mountpoint)) = (parts.next(), parts.next()) else {
        crate::println!("usage: mount <device> <path> [fat32|ext2]");
        return;
    };
    let filesystem_type = parts.next().unwrap_or("fat32");
    if parts.next().is_some() || !matches!(filesystem_type, "fat32" | "ext2") {
        crate::println!("usage: mount <device> <path> [fat32|ext2]");
        return;
    }
    let Some(mountpoint) = resolve_path(current_dir, mountpoint) else {
        crate::println!("mount: invalid mount path");
        return;
    };
    let Some(device) = resolve_mount_device(device_name) else {
        crate::println!(
            "mount: storage device or partition `{device_name}` not found (try `devices`)"
        );
        return;
    };
    if filesystem_type == "ext2" {
        match Ext2::mount(device) {
            Ok(filesystem) => match with_vfs(|vfs| vfs.mount(&mountpoint, filesystem)) {
                Ok(()) => {
                    remember_mounted_device(&mountpoint, device_name);
                    crate::println!("mounted {device_name} at {mountpoint} (ext2, read-write)")
                }
                Err(error) => crate::println!("mount: {mountpoint}: {error:?}"),
            },
            Err(error) => crate::println!("mount: {device_name}: {error:?}"),
        }
    } else {
        match Fat32::mount(device) {
            Ok(filesystem) => match with_vfs(|vfs| vfs.mount(&mountpoint, filesystem)) {
                Ok(()) => {
                    remember_mounted_device(&mountpoint, device_name);
                    crate::println!("mounted {device_name} at {mountpoint} (FAT32, read-write)")
                }
                Err(error) => crate::println!("mount: {mountpoint}: {error:?}"),
            },
            Err(error) => crate::println!("mount: {device_name}: {error:?}"),
        }
    }
}

fn unmount_device(current_dir: &str, arguments: &str) {
    let mut parts = arguments.split_whitespace();
    let (Some(path), None) = (parts.next(), parts.next()) else {
        crate::println!("usage: umount <path>");
        return;
    };
    let Some(path) = resolve_path(current_dir, path) else {
        crate::println!("umount: invalid path");
        return;
    };
    match with_vfs(|vfs| vfs.unmount(&path)) {
        Ok(()) => {
            forget_mounted_device(&path);
            crate::println!("unmounted {path}");
        }
        Err(error) => crate::println!("umount: {path}: {error:?}"),
    }
}

fn remember_mounted_device(mountpoint: &str, device_name: &str) {
    MOUNTED_BLOCK_DEVICES
        .lock()
        .push((String::from(mountpoint), String::from(device_name)));
}

fn forget_mounted_device(mountpoint: &str) {
    MOUNTED_BLOCK_DEVICES
        .lock()
        .retain(|(mounted_at, _)| mounted_at != mountpoint);
}

fn is_block_device_mounted(device_name: &str) -> bool {
    MOUNTED_BLOCK_DEVICES
        .lock()
        .iter()
        .any(|(_, mounted_device)| mounted_device == device_name)
}

fn list_mounts() {
    match with_vfs(|vfs| Ok(vfs.mounts().to_vec())) {
        Ok(mounts) => {
            if mounts.is_empty() {
                crate::println!("no mounted filesystems");
                return;
            }
            crate::println!("Mount point       Filesystem");
            for (mountpoint, filesystem) in mounts {
                crate::println!("{:<18} {}", mountpoint, filesystem);
            }
        }
        Err(error) => crate::println!("df: {error:?}"),
    }
}

fn valid_package_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
}

fn package_registry_has(registry: &str, name: &str) -> bool {
    registry.lines().any(|line| {
        line.split('|')
            .next()
            .is_some_and(|registered| registered == name)
    })
}

fn package_remove_registry(registry: &str, name: &str) -> String {
    let mut output = String::new();
    for line in registry.lines() {
        if line.is_empty() {
            continue;
        }
        if line
            .split('|')
            .next()
            .is_some_and(|registered| registered == name)
        {
            continue;
        }
        if !output.is_empty() {
            output.push('\n');
        }
        output.push_str(line);
    }
    if !output.is_empty() {
        output.push('\n');
    }
    output
}

fn manage_package(current_dir: &str, arguments: &str) {
    let mut parts = arguments.split_whitespace();
    let Some(operation) = parts.next() else {
        crate::println!("usage: pkg list|info|add|update|remove|verify");
        return;
    };
    match operation {
        "list" => {
            match with_vfs(|vfs| {
                let data = read_file_limited(
                    vfs,
                    "/var/lib/octagram/packages/registry.txt",
                    MAX_FILE_OPERATION,
                )?;
                Ok(data)
            }) {
                Ok(bytes) => {
                    let text = core::str::from_utf8(&bytes).unwrap_or("# invalid package registry");
                    if text.is_empty() {
                        crate::println!("no packages installed");
                    } else {
                        for line in text.lines() {
                            let mut fields = line.split('|');
                            if let (Some(name), Some(version), Some(path), Some(size)) =
                                (fields.next(), fields.next(), fields.next(), fields.next())
                            {
                                crate::println!("{name} {version} {path} size={size}");
                            }
                        }
                    }
                }
                Err(error) => crate::println!("pkg: {error:?}"),
            }
        }
        "info" => {
            let Some(name) = parts.next() else {
                crate::println!("usage: pkg info <name>");
                return;
            };
            if !valid_package_name(name) {
                crate::println!("pkg: invalid package name");
                return;
            }
            match with_vfs(|vfs| {
                read_file_limited(
                    vfs,
                    &format!("/var/lib/octagram/packages/{name}.pkg"),
                    MAX_FILE_OPERATION,
                )
            }) {
                Ok(data) => match core::str::from_utf8(&data) {
                    Ok(text) => crate::print!("{text}"),
                    Err(_) => crate::println!("pkg: invalid metadata"),
                },
                Err(error) => crate::println!("pkg info: {name}: {error:?}"),
            }
        }
        "add" | "update" => {
            let (Some(name), Some(source), version) = (parts.next(), parts.next(), parts.next())
            else {
                crate::println!("usage: pkg {operation} <name> <source> [version]");
                return;
            };
            if parts.next().is_some() {
                crate::println!("usage: pkg {operation} <name> <source> [version]");
                return;
            }
            if !valid_package_name(name) {
                crate::println!("pkg: invalid package name");
                return;
            }
            let Some(source) = resolve_path(current_dir, source) else {
                crate::println!("pkg: invalid source path");
                return;
            };
            let version = version.unwrap_or("0");
            let app_path = format!("/apps/{name}");
            let metadata_path = format!("/var/lib/octagram/packages/{name}.pkg");
            match with_vfs(|vfs| {
                let data = read_file_limited(vfs, &source, MAX_TOOLCHAIN_FILE)?;
                if operation == "update" {
                    if vfs.metadata(&app_path).is_ok() {
                        vfs.remove(&app_path)?;
                    }
                    if vfs.metadata(&metadata_path).is_ok() {
                        vfs.remove(&metadata_path)?;
                    }
                } else if vfs.metadata(&app_path).is_ok() {
                    return Err(FsError::AlreadyExists);
                }
                vfs.create_file(&app_path)?;
                let written = vfs.write(&app_path, 0, &data)?;
                if written != data.len() {
                    vfs.remove(&app_path)?;
                    return Err(FsError::NoSpace);
                }
                vfs.set_permissions(&app_path, 0o755)?;
                vfs.create_file(&metadata_path)?;
                let metadata = format!(
                    "name={name}\nversion={version}\npath={app_path}\nsize={}\n",
                    data.len()
                );
                vfs.write(&metadata_path, 0, metadata.as_bytes())?;
                let registry_bytes = read_file_limited(
                    vfs,
                    "/var/lib/octagram/packages/registry.txt",
                    MAX_FILE_OPERATION,
                )
                .unwrap_or_default();
                let registry = core::str::from_utf8(&registry_bytes).unwrap_or("");
                let registry = package_remove_registry(registry, name);
                let entry = format!("{name}|{version}|{app_path}|{}\n", data.len());
                let mut updated = String::from(registry);
                updated.push_str(&entry);
                match vfs.metadata("/var/lib/octagram/packages/registry.txt") {
                    Ok(_) => vfs.remove("/var/lib/octagram/packages/registry.txt")?,
                    Err(FsError::NotFound) => {}
                    Err(error) => return Err(error),
                }
                vfs.create_file("/var/lib/octagram/packages/registry.txt")?;
                vfs.write(
                    "/var/lib/octagram/packages/registry.txt",
                    0,
                    updated.as_bytes(),
                )?;
                Ok(data.len())
            }) {
                Ok(size) => crate::println!("pkg {operation}: {name} {version} size={size}"),
                Err(error) => crate::println!("pkg {operation}: {name}: {error:?}"),
            }
        }
        "remove" => {
            let Some(name) = parts.next() else {
                crate::println!("usage: pkg remove <name>");
                return;
            };
            if !valid_package_name(name) {
                crate::println!("pkg: invalid package name");
                return;
            }
            match with_vfs(|vfs| {
                let app_path = format!("/apps/{name}");
                let metadata_path = format!("/var/lib/octagram/packages/{name}.pkg");
                if vfs.metadata(&app_path).is_ok() {
                    vfs.remove(&app_path)?;
                }
                if vfs.metadata(&metadata_path).is_ok() {
                    vfs.remove(&metadata_path)?;
                }
                let registry_bytes = read_file_limited(
                    vfs,
                    "/var/lib/octagram/packages/registry.txt",
                    MAX_FILE_OPERATION,
                )?;
                let registry = core::str::from_utf8(&registry_bytes).unwrap_or("");
                let updated = package_remove_registry(registry, name);
                vfs.remove("/var/lib/octagram/packages/registry.txt")?;
                vfs.create_file("/var/lib/octagram/packages/registry.txt")?;
                vfs.write(
                    "/var/lib/octagram/packages/registry.txt",
                    0,
                    updated.as_bytes(),
                )?;
                Ok(())
            }) {
                Ok(()) => crate::println!("pkg remove: {name}"),
                Err(error) => crate::println!("pkg remove: {name}: {error:?}"),
            }
        }
        "verify" => {
            let Some(name) = parts.next() else {
                crate::println!("usage: pkg verify <name>");
                return;
            };
            if !valid_package_name(name) {
                crate::println!("pkg: invalid package name");
                return;
            }
            match with_vfs(|vfs| {
                let app_path = format!("/apps/{name}");
                let metadata_path = format!("/var/lib/octagram/packages/{name}.pkg");
                let app = read_file_limited(vfs, &app_path, MAX_TOOLCHAIN_FILE)?;
                let metadata = read_file_limited(vfs, &metadata_path, MAX_FILE_OPERATION)?;
                let metadata = core::str::from_utf8(&metadata).map_err(|_| FsError::InvalidData)?;
                let declared_size = metadata
                    .lines()
                    .find_map(|line| line.strip_prefix("size="))
                    .and_then(|value| value.parse::<usize>().ok())
                    .ok_or(FsError::InvalidData)?;
                if declared_size != app.len() {
                    return Err(FsError::InvalidData);
                }
                let registry = read_file_limited(
                    vfs,
                    "/var/lib/octagram/packages/registry.txt",
                    MAX_FILE_OPERATION,
                )?;
                let registry = core::str::from_utf8(&registry).map_err(|_| FsError::InvalidData)?;
                if !package_registry_has(registry, name) {
                    return Err(FsError::NotFound);
                }
                Ok(app.len())
            }) {
                Ok(size) => crate::println!("pkg verify: {name} OK size={size}"),
                Err(error) => crate::println!("pkg verify: {name}: {error:?}"),
            }
        }
        _ => crate::println!("usage: pkg list|info|add|update|remove|verify"),
    }
}

/// Baca satu baris tanpa menampilkan karakter (untuk kata sandi).
async fn read_secret_line(terminal: usize) -> String {
    let mut value = String::new();
    loop {
        let event = keyboard::next_event_for(terminal).await;
        crate::terminal::set_output_terminal(terminal);
        match event {
            keyboard::KeyEvent::Character('\n' | '\r') => {
                crate::println!("");
                return value;
            }
            keyboard::KeyEvent::Character('\x08' | '\x7f') => {
                value.pop();
            }
            keyboard::KeyEvent::Character(character) if !character.is_control() => {
                value.push(character);
            }
            _ => {}
        }
    }
}

async fn login_user(arguments: &str, current_user: &mut String, terminal: usize) {
    let mut parts = arguments.split_whitespace();
    let name = parts.next().unwrap_or("octagram");
    if parts.next().is_some() || (name != "octagram" && name != "root") {
        crate::println!("login: unknown or unsupported user");
        return;
    }
    if let Some(entry) = crate::auth::load()
        .into_iter()
        .find(|entry| entry.user == name)
    {
        crate::println!("Password for {name}:");
        let password = read_secret_line(terminal).await;
        if !crate::auth::verify(&entry, &password) {
            crate::println!("login: incorrect password");
            return;
        }
    }
    current_user.clear();
    current_user.push_str(name);
    crate::println!("login: session started for {name}");
}

async fn change_password(arguments: &str, current_user: &str, terminal: usize) {
    let mut parts = arguments.split_whitespace();
    let user = parts.next().unwrap_or(current_user);
    if parts.next().is_some() || (user != "octagram" && user != "root") {
        crate::println!("usage: passwd [octagram|root]");
        return;
    }
    if current_user != "root" && current_user != user {
        crate::println!("passwd: only root can change another user's password");
        return;
    }
    crate::println!("New password for {user}:");
    let first = read_secret_line(terminal).await;
    if first.is_empty() {
        crate::println!("passwd: empty password refused");
        return;
    }
    crate::println!("Retype new password:");
    let second = read_secret_line(terminal).await;
    if first != second {
        crate::println!("passwd: passwords do not match");
        return;
    }
    let mut entries = crate::auth::load();
    crate::auth::upsert(
        &mut entries,
        crate::auth::new_entry(user, &first, crate::elf::next_random_u64()),
    );
    match crate::auth::save(&entries) {
        Ok(()) => crate::println!("passwd: password updated for {user}"),
        Err(error) => crate::println!(
            "passwd: cannot write {}: {error:?}",
            crate::auth::SHADOW_PATH
        ),
    }
}

fn list_apps() {
    match with_vfs(|vfs| vfs.read_dir("/apps")) {
        Ok(entries) => {
            if entries.is_empty() {
                crate::println!("no apps installed");
                return;
            }
            for entry in entries {
                crate::println!("/apps/{}", entry.name);
            }
        }
        Err(error) => crate::println!("apps: {error:?}"),
    }
}

fn configure_persistent_home(current_dir: &str, arguments: &str) {
    let mut parts = arguments.split_whitespace();
    let (Some(mount), None) = (parts.next(), parts.next()) else {
        crate::println!("usage: persist <mount>");
        return;
    };
    let Some(mount) = resolve_path(current_dir, mount) else {
        crate::println!("persist: invalid mount path");
        return;
    };
    if mount == "/" {
        crate::println!("persist: refuse RAM root; mount a storage filesystem first");
        return;
    }
    let persistent_home = format!("{mount}/octagram");
    match with_vfs(|vfs| {
        if vfs.metadata(&mount).is_err() {
            return Err(FsError::NotMounted);
        }
        if vfs.metadata(&persistent_home).is_err() {
            vfs.create_dir(&persistent_home)?;
        }
        match vfs.symlink_metadata("/home/octagram") {
            Ok(metadata) if metadata.node_type == NodeType::Symlink => {}
            Ok(_) => {
                vfs.remove("/home/octagram")?;
            }
            Err(FsError::NotFound) => {}
            Err(error) => return Err(error),
        }
        vfs.symlink(&persistent_home, "/home/octagram")?;
        Ok(())
    }) {
        Ok(()) => crate::println!("persistent home configured at {persistent_home}"),
        Err(error) => crate::println!("persist: {persistent_home}: {error:?}"),
    }
}

fn run_toolchain_command(command: &str, current_dir: &str, arguments: &str) {
    let parts = arguments.split_whitespace().collect::<Vec<_>>();
    let Some(output_index) = parts.iter().position(|part| *part == "-o") else {
        crate::println!("usage: {command} <input> [input ...] -o <output>");
        return;
    };
    if output_index == 0 || output_index + 2 != parts.len() {
        crate::println!("usage: {command} <input> [input ...] -o <output>");
        return;
    }
    if command != "ld" && output_index != 1 {
        crate::println!("usage: {command} <input> -o <output>");
        return;
    }

    let mut inputs = Vec::with_capacity(output_index);
    for input in &parts[..output_index] {
        let Some(path) = resolve_path(current_dir, input) else {
            crate::println!("{command}: invalid input path: {input}");
            return;
        };
        match read_toolchain_file(&path) {
            Ok(bytes) => inputs.push((path, bytes)),
            Err(error) => {
                print_fs_error(command, input, error);
                return;
            }
        }
    }
    let Some(output) = resolve_path(current_dir, parts[output_index + 1]) else {
        crate::println!("{command}: invalid output path");
        return;
    };

    let result = match command {
        "as" => crate::toolchain::assemble(&inputs[0].1),
        "cc" => crate::toolchain::compile_with_includes(
            &inputs[0].1,
            &inputs[0].0,
            read_toolchain_file,
        ),
        "ld" => {
            let all_elf_inputs = inputs.iter().all(|(_, bytes)| {
                crate::toolchain::is_elf_object(bytes) || bytes.starts_with(b"!<arch>\n")
            });
            if all_elf_inputs {
                let objects = inputs
                    .iter()
                    .map(|(_, bytes)| bytes.as_slice())
                    .collect::<Vec<_>>();
                crate::toolchain::link_elf_inputs(&objects)
            } else if inputs.len() == 1 {
                crate::toolchain::link(&inputs[0].1)
            } else {
                Err(crate::toolchain::ToolchainError::InvalidElfObject)
            }
        }
        _ => return,
    };
    let output_bytes = match result {
        Ok(bytes) => bytes,
        Err(error) => {
            crate::println!("{command}: {error:?}");
            return;
        }
    };
    match write_toolchain_file(&output, &output_bytes, matches!(command, "ld" | "cc")) {
        Ok(()) => {
            crate::println!("{command}: wrote {} bytes to {output}", output_bytes.len());
            if command == "ld"
                && let Some(entry) = elf_entry_address(&output_bytes)
            {
                crate::println!("ld: entry point {entry:#x}");
            }
        }
        Err(error) => print_fs_error(command, &output, error),
    }
}

/// Read `e_entry` from a produced executable so a failed guest run can be
/// matched against the address the linker chose, without a host disassembler.
fn elf_entry_address(bytes: &[u8]) -> Option<u64> {
    if bytes.len() < 32 || bytes.get(..4) != Some(b"\x7fELF".as_slice()) {
        return None;
    }
    let mut entry = [0u8; 8];
    entry.copy_from_slice(bytes.get(24..32)?);
    Some(u64::from_le_bytes(entry))
}

fn read_toolchain_file(path: &str) -> Result<Vec<u8>, FsError> {
    with_vfs(|vfs| {
        let metadata = vfs.metadata(path)?;
        if metadata.node_type != NodeType::File {
            return Err(FsError::IsDirectory);
        }
        if metadata.len > MAX_TOOLCHAIN_FILE {
            return Err(FsError::NoSpace);
        }
        let mut bytes = Vec::new();
        bytes
            .try_reserve_exact(metadata.len)
            .map_err(|_| FsError::NoSpace)?;
        bytes.resize(metadata.len, 0);
        if vfs.read(path, 0, &mut bytes)? != metadata.len {
            return Err(FsError::IoError);
        }
        Ok(bytes)
    })
}

fn write_toolchain_file(path: &str, bytes: &[u8], executable: bool) -> Result<(), FsError> {
    with_vfs(|vfs| {
        match vfs.metadata(path) {
            Ok(metadata) if metadata.node_type == NodeType::File => vfs.truncate(path, 0)?,
            Ok(_) => return Err(FsError::IsDirectory),
            Err(FsError::NotFound) => vfs.create_file(path)?,
            Err(error) => return Err(error),
        }
        if !bytes.is_empty() && vfs.write(path, 0, bytes)? != bytes.len() {
            return Err(FsError::NoSpace);
        }
        vfs.truncate(path, bytes.len())?;
        if executable {
            let metadata = vfs.metadata(path)?;
            if metadata.permissions & 0o111 == 0 {
                vfs.set_permissions(path, metadata.permissions | 0o111)?;
            }
        }
        Ok(())
    })
}

async fn edit_file(current_dir: &str, arguments: &str, terminal: usize) {
    crate::terminal::set_output_terminal(terminal);
    let Some(path) = path_argument(current_dir, arguments) else {
        crate::println!("usage: edit <path>");
        return;
    };
    let bytes = match open_or_create_editor_file(&path) {
        Ok(bytes) => bytes,
        Err(error) => {
            print_fs_error("edit", &path, error);
            return;
        }
    };
    let mut text = match String::from_utf8(bytes) {
        Ok(text) => text,
        Err(_) => {
            crate::println!("edit: {path}: file is not valid UTF-8");
            return;
        }
    };
    let mut cursor = text.len();
    let mut dirty = false;
    let mut confirming_discard = false;
    let mut status = String::new();
    let mut search = String::new();
    let mut last_search = String::new();
    let mut searching = false;
    let mut viewport = EditorViewport::default();
    render_editor(&path, &text, cursor, &status, terminal, &mut viewport);

    loop {
        let event = keyboard::next_event_for(terminal).await;
        crate::terminal::set_output_terminal(terminal);
        if searching {
            match event {
                keyboard::KeyEvent::Character('\x1b') => {
                    searching = false;
                    status.clear();
                }
                keyboard::KeyEvent::Character('\n' | '\r') => {
                    searching = false;
                    if search.is_empty() {
                        status.clear();
                    } else {
                        last_search = search.clone();
                        match find_next(&text, &last_search, cursor) {
                            Some(position) => {
                                cursor = position;
                                status = alloc::format!("Found: {last_search}");
                            }
                            None => status = alloc::format!("Not found: {last_search}"),
                        }
                    }
                }
                keyboard::KeyEvent::Character('\x08' | '\x7f') => {
                    search.pop();
                    status = alloc::format!("Search: {search}");
                }
                keyboard::KeyEvent::Character(character)
                    if !character.is_control() && search.len() < MAX_EDITOR_SEARCH =>
                {
                    search.push(character);
                    status = alloc::format!("Search: {search}");
                }
                _ => {}
            }
            render_editor(&path, &text, cursor, &status, terminal, &mut viewport);
            continue;
        }
        let previous_cursor = cursor;
        let previous_viewport = (viewport.top_line, viewport.left_column);
        let update_cursor_only = status.is_empty()
            && matches!(
                event,
                keyboard::KeyEvent::Left
                    | keyboard::KeyEvent::Right
                    | keyboard::KeyEvent::Up
                    | keyboard::KeyEvent::Down
            );
        match event {
            keyboard::KeyEvent::Character('\x06') => {
                searching = true;
                search = last_search.clone();
                status = alloc::format!("Search: {search}");
            }
            keyboard::KeyEvent::Character('\x07') => {
                if last_search.is_empty() {
                    status = String::from("Find: Ctrl+F first");
                } else {
                    match find_next(&text, &last_search, next_char_boundary(&text, cursor)) {
                        Some(position) => {
                            cursor = position;
                            status = alloc::format!("Found: {last_search}");
                        }
                        None => status = alloc::format!("Not found: {last_search}"),
                    }
                }
            }
            keyboard::KeyEvent::Character('\x13') => {
                match save_editor_file(&path, &text) {
                    Ok(()) => {
                        dirty = false;
                        status = String::from("Saved");
                    }
                    Err(error) => {
                        status = alloc::format!("Save failed: {error:?}");
                    }
                }
                confirming_discard = false;
            }
            keyboard::KeyEvent::Character('\x11') => {
                if dirty && !confirming_discard {
                    status = String::from("Unsaved changes: Ctrl+Q again to discard");
                    confirming_discard = true;
                } else {
                    crate::terminal::terminal_clear();
                    return;
                }
            }
            keyboard::KeyEvent::Character('\x08' | '\x7f') => {
                if let Some(previous) = previous_char_boundary(&text, cursor) {
                    text.remove(previous);
                    cursor = previous;
                    dirty = true;
                }
                status.clear();
                confirming_discard = false;
            }
            keyboard::KeyEvent::Character('\t') => {
                if insert_editor_text(&mut text, &mut cursor, "\t") {
                    dirty = true;
                }
                status.clear();
                confirming_discard = false;
            }
            keyboard::KeyEvent::Character('\n' | '\r') => {
                if text.len() < MAX_EDITOR_FILE && text.try_reserve(1).is_ok() {
                    text.insert(cursor, '\n');
                    cursor += 1;
                    dirty = true;
                }
                status.clear();
                confirming_discard = false;
            }
            keyboard::KeyEvent::Character(character) if !character.is_control() => {
                if text.len() + character.len_utf8() <= MAX_EDITOR_FILE
                    && text.try_reserve(character.len_utf8()).is_ok()
                {
                    text.insert(cursor, character);
                    cursor += character.len_utf8();
                    dirty = true;
                }
                status.clear();
                confirming_discard = false;
            }
            keyboard::KeyEvent::Left => {
                if let Some(previous) = previous_char_boundary(&text, cursor) {
                    cursor = previous;
                }
                status.clear();
                confirming_discard = false;
            }
            keyboard::KeyEvent::Right => {
                cursor = next_char_boundary(&text, cursor);
                status.clear();
                confirming_discard = false;
            }
            keyboard::KeyEvent::Up => {
                cursor = move_vertical(&text, cursor, false);
                status.clear();
                confirming_discard = false;
            }
            keyboard::KeyEvent::Down => {
                cursor = move_vertical(&text, cursor, true);
                status.clear();
                confirming_discard = false;
            }
            _ => {}
        }
        if update_cursor_only {
            let (columns, rows) = crate::terminal::terminal_dimensions();
            let visible_rows = rows.saturating_sub(2).max(1);
            let (cursor_line, cursor_column) = editor_cursor_position(&text, cursor);
            update_editor_viewport(
                cursor_line,
                cursor_column,
                visible_rows,
                columns,
                &mut viewport,
            );
            if previous_viewport != (viewport.top_line, viewport.left_column) {
                render_editor(&path, &text, cursor, &status, terminal, &mut viewport);
            } else if previous_cursor != cursor {
                render_editor_caret(&text, previous_cursor, terminal, &viewport, false);
                render_editor_caret(&text, cursor, terminal, &viewport, true);
            }
        } else {
            render_editor(&path, &text, cursor, &status, terminal, &mut viewport);
        }
    }
}

fn open_or_create_editor_file(path: &str) -> Result<Vec<u8>, FsError> {
    with_vfs(|vfs| match vfs.metadata(path) {
        Ok(metadata) if metadata.node_type == NodeType::File => {
            read_file_limited(vfs, path, MAX_EDITOR_FILE)
        }
        Ok(_) => Err(FsError::IsDirectory),
        Err(FsError::NotFound) => {
            vfs.create_file(path)?;
            Ok(Vec::new())
        }
        Err(error) => Err(error),
    })
}

fn save_editor_file(path: &str, text: &str) -> Result<(), FsError> {
    with_vfs(|vfs| {
        if !text.is_empty() && vfs.write(path, 0, text.as_bytes())? != text.len() {
            return Err(FsError::NoSpace);
        }
        vfs.truncate(path, text.len())
    })
}

#[derive(Default)]
struct EditorViewport {
    top_line: usize,
    left_column: usize,
}

fn render_editor(
    path: &str,
    text: &str,
    cursor: usize,
    status: &str,
    terminal: usize,
    viewport: &mut EditorViewport,
) {
    let (columns, rows) = crate::terminal::terminal_dimensions();
    let footer_rows = if status.is_empty() { 1 } else { 2 };
    let visible_rows = rows.saturating_sub(1 + footer_rows).max(1);
    let (cursor_line, cursor_column) = editor_cursor_position(text, cursor);
    update_editor_viewport(cursor_line, cursor_column, visible_rows, columns, viewport);

    crate::terminal::terminal_clear_for(terminal);
    render_editor_text_at(terminal, 0, 0, "OCTAGRAM nano - ", columns);
    let prefix_columns = "OCTAGRAM nano - ".chars().count();
    render_editor_text_at(
        terminal,
        0,
        prefix_columns,
        path,
        columns.saturating_sub(prefix_columns),
    );

    let mut lines = text.split('\n').skip(viewport.top_line);
    for row in 0..visible_rows {
        if let Some(line) = lines.next() {
            render_editor_line(terminal, row + 1, line, viewport.left_column, columns);
        }
    }
    render_editor_caret(text, cursor, terminal, viewport, true);

    let help = "Ctrl+S Save  Ctrl+Q Quit  Ctrl+F Find  Ctrl+G Next  Tab Insert  Arrows move";
    let help_row = visible_rows + 1;
    if status.is_empty() {
        render_editor_text_at(terminal, help_row, 0, help, columns);
    } else {
        render_editor_text_at(terminal, help_row, 0, help, columns);
        render_editor_text_at(terminal, help_row + 1, 0, status, columns);
    }
}

fn editor_cursor_position(text: &str, cursor: usize) -> (usize, usize) {
    let before_cursor = &text[..cursor];
    let line = before_cursor.bytes().filter(|byte| *byte == b'\n').count();
    let line_start = before_cursor.rfind('\n').map_or(0, |index| index + 1);
    let column = before_cursor[line_start..].chars().count();
    (line, column)
}

fn update_editor_viewport(
    cursor_line: usize,
    cursor_column: usize,
    visible_rows: usize,
    visible_columns: usize,
    viewport: &mut EditorViewport,
) {
    let visible_rows = visible_rows.max(1);
    let visible_columns = visible_columns.max(1);
    if cursor_line < viewport.top_line {
        viewport.top_line = cursor_line;
    } else if cursor_line >= viewport.top_line.saturating_add(visible_rows) {
        viewport.top_line = cursor_line + 1 - visible_rows;
    }
    if cursor_column < viewport.left_column {
        viewport.left_column = cursor_column;
    } else if cursor_column >= viewport.left_column.saturating_add(visible_columns) {
        viewport.left_column = cursor_column + 1 - visible_columns;
    }
}

fn render_editor_line(
    terminal: usize,
    screen_row: usize,
    line: &str,
    left_column: usize,
    width: usize,
) {
    for (screen_column, character) in line.chars().skip(left_column).take(width).enumerate() {
        crate::terminal::terminal_put_char_at(
            terminal,
            screen_row,
            screen_column,
            editor_display_character(character),
        );
    }
}

fn render_editor_text_at(terminal: usize, row: usize, column: usize, text: &str, width: usize) {
    for (offset, character) in text.chars().take(width).enumerate() {
        crate::terminal::terminal_put_char_at(terminal, row, column + offset, character);
    }
}

fn render_editor_caret(
    text: &str,
    cursor: usize,
    terminal: usize,
    viewport: &EditorViewport,
    visible: bool,
) {
    let (line, column) = editor_cursor_position(text, cursor);
    let screen_row = line.saturating_sub(viewport.top_line) + 1;
    let screen_column = column.saturating_sub(viewport.left_column);
    let character = text
        .split('\n')
        .nth(line)
        .and_then(|line_text| line_text.chars().nth(column))
        .unwrap_or(' ');
    let character = editor_display_character(character);
    if visible {
        crate::terminal::terminal_put_char_at_highlighted(
            terminal,
            screen_row,
            screen_column,
            character,
        );
    } else {
        crate::terminal::terminal_put_char_at(terminal, screen_row, screen_column, character);
    }
}

fn editor_display_character(character: char) -> char {
    if character == '\t' { '>' } else { character }
}

fn insert_editor_text(text: &mut String, cursor: &mut usize, inserted: &str) -> bool {
    let Some(new_length) = text.len().checked_add(inserted.len()) else {
        return false;
    };
    if new_length > MAX_EDITOR_FILE || text.try_reserve(inserted.len()).is_err() {
        return false;
    }
    text.insert_str(*cursor, inserted);
    *cursor += inserted.len();
    true
}

/// Find `pattern` at or after `from`, wrapping around to the start of the file.
fn find_next(text: &str, pattern: &str, from: usize) -> Option<usize> {
    if pattern.is_empty() {
        return None;
    }
    let from = from.min(text.len());
    if let Some(offset) = text[from..].find(pattern) {
        return Some(from + offset);
    }
    text[..from].find(pattern)
}

fn previous_char_boundary(text: &str, cursor: usize) -> Option<usize> {
    text[..cursor]
        .char_indices()
        .next_back()
        .map(|(index, _)| index)
}

fn next_char_boundary(text: &str, cursor: usize) -> usize {
    text[cursor..]
        .chars()
        .next()
        .map_or(cursor, |character| cursor + character.len_utf8())
}

fn move_vertical(text: &str, cursor: usize, down: bool) -> usize {
    let line_start = text[..cursor].rfind('\n').map_or(0, |index| index + 1);
    let column = text[line_start..cursor].chars().count();
    if down {
        let line_end = text[cursor..]
            .find('\n')
            .map_or(text.len(), |index| cursor + index);
        if line_end == text.len() {
            return cursor;
        }
        let next_start = line_end + 1;
        let next_end = text[next_start..]
            .find('\n')
            .map_or(text.len(), |index| next_start + index);
        position_at_column(text, next_start, next_end, column)
    } else {
        let Some(previous_end) = line_start.checked_sub(1) else {
            return cursor;
        };
        let previous_start = text[..previous_end]
            .rfind('\n')
            .map_or(0, |index| index + 1);
        position_at_column(text, previous_start, previous_end, column)
    }
}

fn position_at_column(text: &str, start: usize, end: usize, column: usize) -> usize {
    text[start..end]
        .char_indices()
        .nth(column)
        .map_or(end, |(offset, _)| start + offset)
}

fn read_file(vfs: &mut Vfs, path: &str) -> Result<Vec<u8>, FsError> {
    read_file_limited(vfs, path, MAX_FILE_OPERATION)
}

fn read_file_limited(vfs: &mut Vfs, path: &str, limit: usize) -> Result<Vec<u8>, FsError> {
    let metadata = vfs.metadata(path)?;
    if metadata.node_type != NodeType::File {
        return Err(FsError::IsDirectory);
    }
    if metadata.len > limit {
        return Err(FsError::NoSpace);
    }
    let mut bytes = Vec::new();
    bytes
        .try_reserve_exact(metadata.len)
        .map_err(|_| FsError::NoSpace)?;
    bytes.resize(metadata.len, 0);
    let count = vfs.read(path, 0, &mut bytes)?;
    bytes.truncate(count);
    Ok(bytes)
}

fn path_argument(current_dir: &str, arguments: &str) -> Option<String> {
    let path = arguments.split_whitespace().next()?;
    resolve_path(current_dir, path)
}

fn resolve_path(current_dir: &str, path: &str) -> Option<String> {
    if path.as_bytes().contains(&0) {
        return None;
    }
    let joined = if path.starts_with('/') {
        String::from(path)
    } else {
        alloc::format!("{}/{}", current_dir.trim_end_matches('/'), path)
    };

    let mut components = Vec::new();
    for component in joined.split('/') {
        match component {
            "" | "." => {}
            ".." => {
                components.pop();
            }
            _ => components.push(component),
        }
    }

    let mut normalized = String::new();
    for component in components {
        normalized.push('/');
        normalized.push_str(component);
    }
    if normalized.is_empty() {
        normalized.push('/');
    }
    Some(normalized)
}

fn print_metadata(path: &str, metadata: Metadata) {
    let kind = match metadata.node_type {
        NodeType::File => "file",
        NodeType::Directory => "directory",
        NodeType::Symlink => "symlink",
    };
    crate::println!(
        "{kind}  {:03o}  {} bytes  {path}",
        metadata.permissions,
        metadata.len
    );
}

fn with_vfs<R>(operation: impl FnOnce(&mut Vfs) -> Result<R, FsError>) -> Result<R, FsError> {
    crate::fs::with_vfs(operation).and_then(|result| result)
}

fn print_fs_error(command: &str, path: &str, error: FsError) {
    if error == FsError::NoSpace {
        crate::println!(
            "{command}: {path}: NoSpace (file too large for this command, or the RAM filesystem/heap is full; mount a disk and work there)"
        );
        return;
    }
    crate::println!("{command}: {path}: {error:?}");
}

#[cfg(test)]
mod tests {
    use super::{
        EditorViewport, editor_cursor_position, editor_display_character, insert_editor_text,
        matching_lines, move_vertical, next_char_boundary, parse_grep_arguments,
        parse_ipv4_address, parse_line_selection_arguments, previous_char_boundary,
        COPY_CHUNK, copy_stream, program_candidates, resolve_path, selected_line_range,
        split_partition_device_name,
        split_shell_words, text_counts, update_editor_viewport,
    };
    use super::{
        DEFAULT_PROGRAM_PATH, elf_entry_address, find_next, has_unquoted_operator,
        parse_pipeline_line_count, split_output_redirection, split_shell_pipeline,
    };
    use crate::fs::{FileSystem, FsError, RamFs, Vfs};

    #[test]
    fn default_program_path_covers_bin_and_native_toolchain_staging() {
        assert_eq!(
            DEFAULT_PROGRAM_PATH,
            &["/bin", "/usr/bin", "/usr/local/bin", "/toolchain/bin"]
        );
        let paths = DEFAULT_PROGRAM_PATH
            .iter()
            .map(|path| String::from(*path))
            .collect::<Vec<_>>();
        assert_eq!(
            program_candidates("/", "rustc", &paths),
            Some(vec![
                "/bin/rustc".into(),
                "/usr/bin/rustc".into(),
                "/usr/local/bin/rustc".into(),
                "/toolchain/bin/rustc".into(),
            ])
        );
    }

    #[test]
    fn parses_gpt_partition_device_names_for_mkfs() {
        assert_eq!(split_partition_device_name("sata0p2"), Some(("sata0", 2)));
        assert_eq!(split_partition_device_name("usb12p7"), Some(("usb12", 7)));
        assert_eq!(split_partition_device_name("sata0p0"), None);
        assert_eq!(split_partition_device_name("sata0p"), None);
        assert_eq!(split_partition_device_name("sata0"), None);
        assert_eq!(split_partition_device_name("sata0p2x"), None);
    }

    #[test]
    fn resolves_relative_and_absolute_paths_from_current_directory() {
        assert_eq!(
            resolve_path("/home/user", "notes"),
            Some("/home/user/notes".into())
        );
        assert_eq!(
            resolve_path("/home/user", "/etc/config"),
            Some("/etc/config".into())
        );
        assert_eq!(resolve_path("/", "bin"), Some("/bin".into()));
    }

    #[test]
    fn normalizes_dot_segments_and_keeps_paths_inside_root() {
        assert_eq!(
            resolve_path("/home/user", ".././notes"),
            Some("/home/notes".into())
        );
        assert_eq!(resolve_path("/home", "../../../"), Some("/".into()));
    }

    #[test]
    fn searches_program_names_in_path_and_resolves_explicit_paths() {
        let paths = vec!["/bin".into(), "/mnt/bin".into()];
        assert_eq!(
            program_candidates("/home/user", "program.elf", &paths),
            Some(vec![
                "/bin/program.elf".into(),
                "/mnt/bin/program.elf".into()
            ])
        );
        assert_eq!(
            program_candidates("/home/user", "./program.elf", &paths),
            Some(vec!["/home/user/program.elf".into()])
        );
    }

    #[test]
    fn splits_quoted_program_arguments() {
        assert_eq!(
            split_shell_words(r#"one "two words" 'three' escaped\ value"#),
            Ok(vec![
                "one".into(),
                "two words".into(),
                "three".into(),
                "escaped value".into()
            ])
        );
        assert!(split_shell_words("\"unclosed").is_err());
    }

    #[test]
    fn selects_head_and_tail_lines_with_empty_and_oversized_counts() {
        assert_eq!(selected_line_range(4, 2, false), 0..2);
        assert_eq!(selected_line_range(4, 2, true), 2..4);
        assert_eq!(selected_line_range(4, 0, true), 4..4);
        assert_eq!(selected_line_range(4, 8, false), 0..4);
    }

    #[test]
    fn parses_line_counts_and_literal_grep_arguments() {
        let head_words = split_shell_words("-n 2 'two words.txt'").unwrap();
        assert_eq!(
            parse_line_selection_arguments(&head_words),
            Ok((2, "two words.txt"))
        );
        assert!(
            parse_line_selection_arguments(&split_shell_words("-n many file").unwrap()).is_err()
        );

        let grep_words = split_shell_words("-n 'two words' file.txt").unwrap();
        assert_eq!(
            parse_grep_arguments(&grep_words),
            Ok((true, "two words", "file.txt"))
        );
        assert!(parse_grep_arguments(&split_shell_words("pattern").unwrap()).is_err());
    }

    #[test]
    fn matches_literal_text_and_preserves_line_numbers() {
        assert_eq!(
            matching_lines("one\nneedle\nother needle\n", "needle").collect::<Vec<_>>(),
            vec![(1, "needle"), (2, "other needle")]
        );
    }

    #[test]
    fn counts_newlines_words_and_utf8_bytes() {
        assert_eq!(text_counts("é\none two"), (1, 3, 10));
        assert_eq!(text_counts(""), (0, 0, 0));
    }

    #[test]
    fn parses_only_four_valid_ipv4_octets() {
        assert_eq!(parse_ipv4_address("192.168.42.1"), Some([192, 168, 42, 1]));
        assert_eq!(parse_ipv4_address("192.168.42.256"), None);
        assert_eq!(parse_ipv4_address("192.168.42"), None);
        assert_eq!(parse_ipv4_address("192.168.42.1.extra"), None);
    }

    #[test]
    fn editor_cursor_moves_between_lines_and_utf8_characters() {
        let text = "aé\nxy";
        assert_eq!(previous_char_boundary(text, 3), Some(1));
        assert_eq!(next_char_boundary(text, 1), 3);
        assert_eq!(move_vertical(text, 3, true), 6);
        assert_eq!(move_vertical(text, 5, false), 1);
        assert_eq!(editor_cursor_position("alpha\néx", 8), (1, 1));
    }

    #[test]
    fn editor_tab_inserts_a_literal_tab_at_the_cursor() {
        let mut text = String::from("make");
        let mut cursor = 2;

        assert!(insert_editor_text(&mut text, &mut cursor, "\t"));
        assert_eq!(text, "ma\tke");
        assert_eq!(cursor, 3);
        assert_eq!(editor_display_character('\t'), '>');
    }

    #[test]
    fn reads_the_entry_point_only_from_elf_output() {
        let mut executable = alloc::vec![0u8; 32];
        executable[..4].copy_from_slice(b"\x7fELF");
        executable[24..32].copy_from_slice(&0x4012_34u64.to_le_bytes());
        assert_eq!(elf_entry_address(&executable), Some(0x4012_34));
        assert_eq!(elf_entry_address(b"OCTOBJ1\0short"), None);
        assert_eq!(elf_entry_address(&executable[..16]), None);
    }

    #[test]
    fn finds_search_matches_and_wraps_from_the_cursor() {
        let text = "alpha beta\ngamma beta\n";
        assert_eq!(find_next(text, "beta", 0), Some(6));
        assert_eq!(find_next(text, "beta", 7), Some(17));
        assert_eq!(find_next(text, "beta", 18), Some(6));
        assert_eq!(find_next(text, "missing", 0), None);
        assert_eq!(find_next(text, "", 0), None);
    }

    #[test]
    fn splits_pipeline_stages_outside_quotes() {
        assert_eq!(
            split_shell_pipeline("cat a.c | grep -n 'x | y' | wc"),
            Some(vec![
                "cat a.c".into(),
                "grep -n 'x | y'".into(),
                "wc".into()
            ])
        );
        assert_eq!(split_shell_pipeline("cat a.c |"), None);
        assert_eq!(split_shell_pipeline("cat 'a.c"), None);
    }

    #[test]
    fn detects_only_unquoted_pipeline_and_redirection_operators() {
        assert!(has_unquoted_operator("echo hi > /tmp/x"));
        assert!(has_unquoted_operator("cat a | wc"));
        assert!(!has_unquoted_operator("grep 'a>b' file"));
        assert!(!has_unquoted_operator("grep \"a|b\" file"));
    }

    #[test]
    fn splits_output_redirection_and_keeps_append_mode() {
        assert_eq!(
            split_output_redirection("grep -n x a.c >> out.txt"),
            Some(("grep -n x a.c".into(), Some((true, "out.txt".into()))))
        );
        assert_eq!(
            split_output_redirection("wc a.c > out.txt"),
            Some(("wc a.c".into(), Some((false, "out.txt".into()))))
        );
        assert_eq!(
            split_output_redirection("cat a.c"),
            Some(("cat a.c".into(), None))
        );
        assert_eq!(split_output_redirection("echo hi >"), None);
    }

    #[test]
    fn parses_pipeline_line_counts_with_default_ten() {
        assert_eq!(parse_pipeline_line_count(&[]), Ok(10));
        assert_eq!(parse_pipeline_line_count(&["-n".into(), "3".into()]), Ok(3));
        assert!(parse_pipeline_line_count(&["many".into()]).is_err());
    }

    #[test]
    fn editor_viewport_scrolls_only_when_cursor_reaches_an_edge() {
        let mut viewport = EditorViewport::default();
        update_editor_viewport(2, 4, 3, 5, &mut viewport);
        assert_eq!((viewport.top_line, viewport.left_column), (0, 0));

        update_editor_viewport(3, 5, 3, 5, &mut viewport);
        assert_eq!((viewport.top_line, viewport.left_column), (1, 1));

        update_editor_viewport(0, 0, 3, 5, &mut viewport);
        assert_eq!((viewport.top_line, viewport.left_column), (0, 0));
    }

    #[test]
    fn streams_copies_across_chunks_and_replaces_existing_targets() {
        let mut root = RamFs::new();
        root.create_file("/source").unwrap();
        // Larger than COPY_CHUNK so the copy loop performs several writes.
        let content = alloc::vec![0x5Au8; COPY_CHUNK + 4097];
        root.write("/source", 0, &content).unwrap();
        root.create_file("/target").unwrap();
        root.write("/target", 0, &[0xFFu8; 32]).unwrap();
        let mut vfs = Vfs::new();
        vfs.mount("/", root).unwrap();

        copy_stream(&mut vfs, "/source", "/target").unwrap();

        let metadata = vfs.metadata("/target").unwrap();
        assert_eq!(metadata.len, content.len());
        let mut actual = alloc::vec![0u8; metadata.len];
        assert_eq!(vfs.read("/target", 0, &mut actual), Ok(metadata.len));
        assert_eq!(actual, content);
    }

    #[test]
    fn copy_stream_keeps_the_target_when_the_source_is_missing() {
        let mut root = RamFs::new();
        root.create_file("/target").unwrap();
        root.write("/target", 0, b"keep me").unwrap();
        let mut vfs = Vfs::new();
        vfs.mount("/", root).unwrap();

        assert_eq!(
            copy_stream(&mut vfs, "/missing", "/target"),
            Err(FsError::NotFound)
        );
        assert_eq!(vfs.metadata("/target").unwrap().len, 7);
    }
}
