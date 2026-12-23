//! The scripts a setup runs on the host, and what puts their values and
//! themselves into a command: POSIX `sh` scripts for Unix hosts, PowerShell
//! for Windows ones, each answering in `@key=value` lines.

use std::fmt::Write as _;

use stencil_encoding::base64::{Engine as _, STANDARD};

/// Reports what the host is and has, as `@key=value` lines. A `tern`
/// counts (`@tern`, `@version`) only when it answers `--version` within 5 s
/// (an old build opens a window instead) and has `tern remote host-key` and
/// `tern remote install --user` (as root, `tern remote host-key --user` too:
/// a Tern that serves root its own service). A Mac needing its background
/// job installed must also support `remote install --user --start`. The first
/// other one found is `@stale`. It looks on `PATH`, in `~/.local/bin`,
/// `/usr/local/bin`, then (macOS) in `/Applications/Tern.app` and
/// `~/Applications/Tern.app`.
pub(super) const INSPECT: &str = r#"set -u
bounded() {
	if command -v timeout >/dev/null 2>&1; then
		timeout 5 "$@"
	else
		"$@" &
		pid=$!
		(sleep 5; kill "$pid") >/dev/null 2>&1 &
		killer=$!
		wait "$pid"
		kill "$killer" 2>/dev/null
	fi
}
capable() {
	if [ "$(id -u)" = 0 ]; then
		usage='^usage: tern remote host-key \[--user'
	else
		usage='^usage: tern remote host-key'
	fi
	bounded "$1" remote host-key --setup-probe 2>&1 | grep -q "$usage" \
		&& bounded "$1" remote install --setup-probe 2>&1 | grep -q -- "$install_option"
}
main() {
	os=$(uname -s 2>/dev/null)
	echo "@os=$os"
	echo "@arch=$(uname -m 2>/dev/null)"
	libc=gnu
	if [ "$os" = Linux ]; then
		if ldd --version 2>&1 | grep -qi musl; then
			libc=musl
		elif ! command -v ldd >/dev/null 2>&1 && ls /lib/ld-musl-* >/dev/null 2>&1; then
			libc=musl
		fi
	fi
	echo "@libc=$libc"
	echo "@user=$(id -un 2>/dev/null)"
	service=none
	if [ "$os" = Darwin ]; then
		if [ -e /Library/LaunchDaemons/so.stencil.tern.remote.plist ]; then
			service=system
		elif launchctl print "user/$(id -u)/so.stencil.tern.remote" >/dev/null 2>&1; then
			service=user
		elif launchctl print "gui/$(id -u)/so.stencil.tern.remote" >/dev/null 2>&1; then
			service=gui
		fi
	elif command -v systemctl >/dev/null 2>&1; then
		# Without a logind session (some ssh setups) only a lingering user
		# manager answers, and only at its runtime directory.
		if [ -z "${XDG_RUNTIME_DIR:-}" ] && [ -d "/run/user/$(id -u)" ]; then
			export XDG_RUNTIME_DIR="/run/user/$(id -u)"
		fi
		if systemctl is-active --quiet tern-remote.service 2>/dev/null; then
			service=system
		elif systemctl --user is-active --quiet tern-remote.service 2>/dev/null; then
			service=user
		fi
		if systemctl --user show-environment >/dev/null 2>&1; then
			echo "@systemd=1"
		elif [ -d /run/systemd/system ] && command -v loginctl >/dev/null 2>&1; then
			echo "@logind=1"
		fi
	fi
	if [ "$service" = none ] && pgrep -u "$(id -u)" -f 'remote serve' >/dev/null 2>&1; then
		service=process
	fi
	echo "@service=$service"
	install_option=--user
	if [ "$os" = Darwin ] && { [ "$service" = none ] || [ "$service" = gui ]; }; then
		install_option=--start
	fi
	seen=
	stale=
	# macOS: also the app as its disk image installs it, then as setup does.
	exe=Tern.app/Contents/MacOS/tern
	for tern in "$(command -v tern 2>/dev/null)" "$HOME/.local/bin/tern" /usr/local/bin/tern \
		"/Applications/$exe" "$HOME/Applications/$exe"; do
		[ -n "$tern" ] && [ -x "$tern" ] || continue
		case " $seen " in *" $tern "*) continue ;; esac
		seen="$seen $tern"
		version=$(bounded "$tern" --version 2>/dev/null </dev/null | head -n 1)
		case $version in
		"tern "*)
			if capable "$tern"; then
				echo "@tern=$tern"
				echo "@version=$version"
				stale=
				break
			fi
			;;
		esac
		[ -n "$stale" ] || stale=$tern
	done
	if [ -n "$stale" ]; then
		echo "@stale=$stale"
	fi
	if command -v loginctl >/dev/null 2>&1; then
		echo "@linger=$(loginctl show-user "$(id -un)" -p Linger --value 2>/dev/null)"
	fi
	addrs=$(hostname -I 2>/dev/null)
	if [ -z "$addrs" ] && command -v ip >/dev/null 2>&1; then
		addrs=$(ip -o addr show 2>/dev/null | awk '{ split($4, a, "/"); print a[1] }')
	fi
	if [ -z "$addrs" ] && command -v ifconfig >/dev/null 2>&1; then
		addrs=$(ifconfig 2>/dev/null | awk '$1 == "inet" || $1 == "inet6" { print $2 }')
	fi
	for addr in $addrs; do
		echo "@addr=$addr"
	done
	for tool in curl wget; do
		if command -v "$tool" >/dev/null 2>&1; then
			echo "@fetch=$tool"
			break
		fi
	done
	for tool in sha256sum shasum; do
		if command -v "$tool" >/dev/null 2>&1; then
			echo "@hasher=$tool"
			break
		fi
	done
}
main </dev/null
"#;

/// Downloads `$url` (or takes the archive this machine sent) and checks its
/// SHA-256 `$sum`. On Linux it unpacks the tarball's `tern/tern` into
/// `~/.local/share/tern/build` and answers `~/.local/bin/tern`, linked to
/// it; on macOS it unzips the zip's `Tern.app` with `ditto` (keeping its
/// signature) beside `~/Applications/Tern.app`, renames it into place and
/// answers its `Contents/MacOS/tern` (`~/.local/bin/tern` links to it too).
pub(super) const INSTALL: &str = r#"set -u
fail() {
	echo "@error=$1"
	exit "${2:-1}"
}
linux() {
	tar -xzf "$archive" -C "$work" || fail "Couldn't unpack the Tern tarball"
	[ -x "$work/tern/tern" ] || fail "The archive has no executable tern/tern"
	rm -rf "$dest/build.old"
	if [ -e "$dest/build" ]; then
		mv "$dest/build" "$dest/build.old" || fail "Couldn't move the old build aside"
	fi
	mv "$work/tern" "$dest/build" || fail "Couldn't move Tern into $dest/build"
	rm -rf "$dest/build.old"
	ln -sfn "$dest/build/tern" "$bin/tern" || fail "Couldn't link $bin/tern"
	tern="$bin/tern"
}
macos() {
	ditto -x -k "$archive" "$work" || fail "Couldn't unzip the Tern archive (ditto -x -k)"
	exe=Tern.app/Contents/MacOS/tern
	[ -x "$work/$exe" ] || fail "The archive has no executable $exe"
	app="$dest/Tern.app"
	old="$dest/.Tern.app.old-$$"
	if [ -e "$app" ]; then
		mv "$app" "$old" || fail "Couldn't move the old $app aside"
	fi
	if ! mv "$work/Tern.app" "$app"; then
		[ -e "$old" ] && mv "$old" "$app"
		fail "Couldn't move Tern.app into $dest"
	fi
	rm -rf "$old"
	ln -sfn "$dest/$exe" "$bin/tern" || fail "Couldn't link $bin/tern"
	tern="$dest/$exe"
}
main() {
	os=$(uname -s)
	if [ "$os" = Darwin ]; then
		dest="$HOME/Applications"
	else
		dest="$HOME/.local/share/tern"
	fi
	bin="$HOME/.local/bin"
	mkdir -p "$dest" "$bin" || fail "Couldn't create $dest and $bin"
	# Unpacked beside where it goes: moving it into place is a rename.
	work=$(mktemp -d "$dest/.tern-setup.XXXXXX") || fail "Couldn't create a folder in $dest"
	trap 'rm -rf "$work"' EXIT
	archive="$work/tern.archive"
	if [ -n "$url" ]; then
		case $fetch in
		curl) curl -fsSL --retry 3 -o "$archive" "$url" ;;
		*) wget -q -O "$archive" "$url" ;;
		esac || fail "Couldn't download Tern from $url" 3
	else
		mv "$HOME/.tern-setup.archive" "$archive" || fail "The archive sent is missing"
	fi
	case $hasher in
	sha256sum) got=$(sha256sum "$archive") ;;
	shasum) got=$(shasum -a 256 "$archive") ;;
	*) got=$sum ;;
	esac
	[ "${got%% *}" = "$sum" ] || fail "The downloaded Tern doesn't match its checksum"
	if [ "$os" = Darwin ]; then
		macos
	else
		linux
	fi
	echo "@tern=$tern"
	echo "@version=$("$tern" --version 2>/dev/null | head -n 1)"
}
main </dev/null
"#;

/// Lets `$key` in, starts the service as `$start` says (with `$tern`) and
/// reports its host key.
pub(super) const SERVICE: &str = r#"set -u
fail() {
	echo "@error=$1"
	exit 1
}
main() {
	dir="$HOME/.ssh"
	keys="$dir/authorized_keys"
	# The same key may be in already with other options or another comment:
	# match its type and blob only.
	set -f
	set -- $key
	set +f
	if ! awk -v t="$1" -v b="$2" \
		'{ for (i = 1; i < NF; i++) if ($i == t && $(i + 1) == b) found = 1 }
		END { exit !found }' "$keys" 2>/dev/null; then
		if { [ -d "$dir" ] || mkdir -m 700 "$dir"; } 2>/dev/null &&
			(umask 077 && printf '%s\n' "$key" >>"$keys") 2>/dev/null; then
			echo "@authorized=1"
		else
			echo "@unauthorized=$keys"
		fi
	fi
	if [ "$start" = systemd ]; then
		# Without a logind session the user manager runs only lingering, and
		# answers only at its runtime directory.
		uid=$(id -u)
		if ! systemctl --user show-environment >/dev/null 2>&1; then
			loginctl enable-linger "$(id -un)" >/dev/null 2>&1 && linger=yes
			export XDG_RUNTIME_DIR="/run/user/$uid"
			n=0
			while [ "$n" -lt 10 ] && ! systemctl --user show-environment >/dev/null 2>&1; do
				sleep 1
				n=$((n + 1))
			done
		fi
		if ! systemctl --user show-environment >/dev/null 2>&1; then
			echo "@nosystemd=1"
			start=detached
		fi
	fi
	echo "@started=$start"
	case $start in
	systemd | launchd)
		set -- --user
		if [ "$start" = launchd ]; then
			set -- --user --start
		fi
		out=$("$tern" remote install "$@" 2>&1) \
			|| fail "tern remote install $* failed: $(printf '%s\n' "$out" | tail -n 1)"
		printf '%s\n' "$out" | sed -n 's/^WARNING: /@warning=/p'
		;;
	esac
	case $start in
	systemd)
		systemctl --user daemon-reload || fail "systemctl --user daemon-reload failed"
		systemctl --user enable --now tern-remote.service >/dev/null \
			|| fail "systemctl --user couldn't start tern-remote.service"
		if [ "$linger" != yes ]; then
			loginctl enable-linger "$(id -un)" >/dev/null 2>&1 || echo "@linger=refused"
		fi
		;;
	system)
		if [ "$(uname -s)" = Darwin ] && ! launchctl print system/so.stencil.tern.remote >/dev/null 2>&1; then
			fail "The system service is installed but not loaded: on the Mac run sudo launchctl bootstrap system /Library/LaunchDaemons/so.stencil.tern.remote.plist"
		fi
		;;
	detached)
		logs="$HOME/.local/state/tern"
		mkdir -p "$logs" || fail "Couldn't create $logs"
		if command -v setsid >/dev/null 2>&1; then
			setsid "$tern" remote serve --user >>"$logs/remote.log" 2>&1 </dev/null &
		else
			nohup "$tern" remote serve --user >>"$logs/remote.log" 2>&1 </dev/null &
		fi
		pid=$!
		sleep 1
		kill -0 "$pid" 2>/dev/null \
			|| fail "tern remote serve --user stopped: $(tail -n 1 "$logs/remote.log")"
		;;
	esac
	# Root's own service keeps its key apart from the system service's.
	if [ "$start" != system ] && [ "$(id -u)" = 0 ]; then
		set -- --user
	else
		set --
	fi
	if out=$("$tern" remote host-key "$@" 2>/dev/null); then
		printf '@hostkey=%s\n' "$out"
	else
		printf '@hostkey-error=%s\n' "$("$tern" remote host-key "$@" 2>&1 >/dev/null | tail -n 1)"
	fi
}
main </dev/null
"#;

/// What the command `ssh` runs on a Windows host has Windows PowerShell run
/// ([`encoded`]): reads the script's `len` bytes from standard input as
/// UTF-8 and runs it, answering on the same standard output and exiting
/// with its own status. It reads a known length rather than to the end:
/// over Win32-OpenSSH, .NET Framework's console stdin never reports the
/// end of more than 4096 bytes, so reading to it hangs (tern-sdk#373).
pub(super) fn bootstrap(len: usize) -> String {
	format!(
		"$i = [Console]::OpenStandardInput(); $b = New-Object byte[] {len}; $o = 0; while ($o -lt \
		 {len}) {{ $r = $i.Read($b, $o, {len} - $o); if ($r -le 0) {{ break }}; $o += $r }}; & \
		 ([ScriptBlock]::Create((New-Object Text.UTF8Encoding $false).GetString($b, 0, $o)))"
	)
}

/// What every Windows script starts with, before its variables: errors
/// stop it; `Say` answers a `@key=value` line in UTF-8 (a line break in
/// the value a space); `Fail` answers `@error`, printing what `$cause` (an
/// error record) says on standard error, and exits with `$code`; `Last`
/// is a text's last line that is not blank; `Run` runs a program with
/// `$arguments`, its standard input closed, for up to `$seconds`,
/// answering its exit `Code` (`$null` when it did not run or end in time),
/// `Out` and `Err`.
pub(super) const WIN_PRELUDE: &str = r#"$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'
$utf8 = New-Object Text.UTF8Encoding $false
$answers = New-Object IO.StreamWriter -ArgumentList ([Console]::OpenStandardOutput()), $utf8
$answers.AutoFlush = $true
function Say($key, $value) {
	$answers.Write("@$key=$("$value" -replace '[\r\n]+', ' ')`n")
}
function Fail($message, $code = 1, $cause = $null) {
	if ($cause) {
		[Console]::Error.WriteLine($cause.Exception.Message)
	}
	Say error $message
	exit $code
}
function Last($text) {
	@("$text" -split '\r?\n' | Where-Object { $_.Trim() }) | Select-Object -Last 1
}
function Run($exe, $arguments, $seconds) {
	$ran = [pscustomobject]@{ Code = $null; Out = ''; Err = '' }
	$info = New-Object Diagnostics.ProcessStartInfo
	$info.FileName = $exe
	$info.Arguments = $arguments
	$info.UseShellExecute = $false
	$info.CreateNoWindow = $true
	$info.RedirectStandardInput = $true
	$info.RedirectStandardOutput = $true
	$info.RedirectStandardError = $true
	$info.StandardOutputEncoding = $utf8
	$info.StandardErrorEncoding = $utf8
	try {
		$process = [Diagnostics.Process]::Start($info)
	} catch {
		$ran.Err = $_.Exception.Message
		return $ran
	}
	$process.StandardInput.Close()
	$out = $process.StandardOutput.ReadToEndAsync()
	$err = $process.StandardError.ReadToEndAsync()
	if ($process.WaitForExit($seconds * 1000)) {
		$ran.Code = $process.ExitCode
	} else {
		try { $process.Kill() } catch {}
	}
	# What the program started may hold its output open: read what came.
	if ($out.Wait(2000)) {
		$ran.Out = $out.Result
	}
	if ($err.Wait(2000)) {
		$ran.Err = $err.Result
	}
	if ($null -eq $ran.Code) {
		$ran.Err = "$($ran.Err)`n$exe $arguments didn't end within $seconds s"
	}
	$ran
}
"#;

/// [`INSPECT`] for Windows: `@os=Windows`, the CPU as Windows names it
/// (lowercase: `amd64`, `arm64`), the user, a `tern` (on `PATH`, else
/// `tern.com` or `tern.exe` where the installer puts it) that counts as
/// `INSPECT`'s does, else `@stale`; `@service=user` while the user
/// service's control pipe (`\\.\pipe\tern-<user>-remote`) is there; the
/// interfaces' addresses; PowerShell's own download and hash commands.
pub(super) const WIN_INSPECT: &str = r#"function Capable($tern) {
	$key = Run $tern 'remote host-key --setup-probe' 5
	if ("$($key.Out)`n$($key.Err)" -notmatch '(?m)^usage: tern remote host-key') {
		return $false
	}
	$install = Run $tern 'remote install --setup-probe' 5
	"$($install.Out)`n$($install.Err)".Contains('--user')
}
# A 32-bit PowerShell on 64-bit Windows says x86; the system's CPU is here.
$arch = $env:PROCESSOR_ARCHITEW6432
if (-not $arch) {
	$arch = $env:PROCESSOR_ARCHITECTURE
}
Say os Windows
Say arch ("$arch".ToLowerInvariant())
Say user $env:USERNAME
$candidates = @()
$command = Get-Command tern -CommandType Application -ErrorAction SilentlyContinue |
	Select-Object -First 1
if ($command) {
	$candidates += $command.Path
}
if ($env:LOCALAPPDATA) {
	$programs = Join-Path (Join-Path $env:LOCALAPPDATA 'Programs') 'Tern'
	$candidates += (Join-Path $programs 'tern.com'), (Join-Path $programs 'tern.exe')
}
# tern.com and tern.exe in one folder are one build: the first found speaks.
$seen = @()
$stale = $null
foreach ($tern in $candidates) {
	$folder = Split-Path -Parent $tern
	if ($seen -contains $folder -or -not (Test-Path -LiteralPath $tern -PathType Leaf)) {
		continue
	}
	$seen += $folder
	$version = @((Run $tern '--version' 5).Out -split '\r?\n')[0].Trim()
	if ($version -like 'tern *' -and (Capable $tern)) {
		Say tern $tern
		Say version $version
		$stale = $null
		break
	}
	if (-not $stale) {
		$stale = $tern
	}
}
if ($stale) {
	Say stale $stale
}
$service = 'none'
try {
	$pipe = "tern-$($env:USERNAME)-remote"
	$pipes = [IO.Directory]::GetFiles('\\.\pipe\')
	if ($pipes | Where-Object { [IO.Path]::GetFileName($_) -eq $pipe }) {
		$service = 'user'
	}
} catch {}
Say service $service
try {
	foreach ($interface in [Net.NetworkInformation.NetworkInterface]::GetAllNetworkInterfaces()) {
		if ($interface.OperationalStatus -ne 'Up' -or $interface.NetworkInterfaceType -eq 'Loopback') {
			continue
		}
		foreach ($unicast in $interface.GetIPProperties().UnicastAddresses) {
			Say addr ($unicast.Address.ToString())
		}
	}
} catch {}
Say fetch Invoke-WebRequest
Say hasher Get-FileHash
"#;

/// Takes the archive's `len` bytes this machine sends on standard input
/// into `%USERPROFILE%\.tern-setup.zip`, where [`WIN_INSTALL`] looks for
/// it; a known length, not to the end, as in [`bootstrap`].
pub(super) fn win_receive(len: u64) -> String {
	format!(
		r"$ErrorActionPreference = 'Stop'
$i = [Console]::OpenStandardInput()
$file = [IO.File]::Create((Join-Path $HOME '.tern-setup.zip'))
try {{
	$b = New-Object byte[] 65536
	$left = [long]{len}
	while ($left -gt 0) {{
		$r = $i.Read($b, 0, [int][Math]::Min([long]$b.Length, $left))
		if ($r -le 0) {{ break }}
		$file.Write($b, 0, $r)
		$left -= $r
	}}
}} finally {{
	$file.Dispose()
}}
"
	)
}

/// [`INSTALL`] for Windows: downloads `$url` (or takes the archive this
/// machine sent), checks its SHA-256 `$sum`, unpacks it and moves the
/// entries of its `tern` folder into `%LOCALAPPDATA%\Programs\Tern`, each
/// one there first set aside as `.<name>.old-<stamp>` (a running program
/// can be renamed, not replaced; the updater deletes what is set aside)
/// and everything put back should a move fail. Answers `tern.com` (which
/// runs commands and waits for them) as `@tern`.
pub(super) const WIN_INSTALL: &str = r#"$dir = Join-Path (Join-Path $env:LOCALAPPDATA 'Programs') 'Tern'
$stamp = [DateTimeOffset]::UtcNow.ToUnixTimeMilliseconds()
$work = Join-Path $dir ".setup-$stamp"
try {
	[void][IO.Directory]::CreateDirectory($work)
} catch {
	Fail "Couldn't create a folder in $dir" 1 $_
}
try {
	$archive = Join-Path $work 'tern.zip'
	if ($url) {
		try {
			# Older Windows PowerShell offers only TLS 1.0 and 1.1 by default.
			[Net.ServicePointManager]::SecurityProtocol =
				[Net.ServicePointManager]::SecurityProtocol -bor [Net.SecurityProtocolType]::Tls12
			Invoke-WebRequest -UseBasicParsing -Uri $url -OutFile $archive
		} catch {
			Fail "Couldn't download Tern" 3 $_
		}
	} else {
		try {
			Move-Item -LiteralPath (Join-Path $HOME '.tern-setup.zip') -Destination $archive
		} catch {
			Fail 'The archive sent is missing' 1 $_
		}
	}
	if ((Get-FileHash -Algorithm SHA256 -LiteralPath $archive).Hash -ne $sum) {
		Fail "The downloaded Tern doesn't match its checksum"
	}
	try {
		Add-Type -AssemblyName System.IO.Compression.FileSystem
		[IO.Compression.ZipFile]::ExtractToDirectory($archive, $work)
	} catch {
		Fail "Couldn't unpack Tern" 1 $_
	}
	$new = Join-Path $work 'tern'
	if (-not (Test-Path -LiteralPath (Join-Path $new 'tern.exe') -PathType Leaf)) {
		Fail 'The archive has no tern\tern.exe'
	}
	$moves = @()
	try {
		foreach ($entry in @(Get-ChildItem -LiteralPath $new -Force)) {
			$move = [pscustomobject]@{ To = (Join-Path $dir $entry.Name); Aside = $null; Placed = $false }
			$moves += $move
			if (Test-Path -LiteralPath $move.To) {
				$aside = Join-Path $dir ".$($entry.Name).old-$stamp"
				Move-Item -LiteralPath $move.To -Destination $aside
				$move.Aside = $aside
			}
			Move-Item -LiteralPath $entry.FullName -Destination $move.To
			$move.Placed = $true
		}
	} catch {
		$cause = $_
		foreach ($move in $moves) {
			if ($move.Placed) {
				Remove-Item -LiteralPath $move.To -Recurse -Force -ErrorAction SilentlyContinue
			}
			if ($move.Aside) {
				Move-Item -LiteralPath $move.Aside -Destination $move.To -ErrorAction SilentlyContinue
			}
		}
		Fail "Couldn't move Tern into $dir" 1 $cause
	}
	# What runs (the session daemon, a window) stays set aside.
	foreach ($move in $moves) {
		if ($move.Aside) {
			Remove-Item -LiteralPath $move.Aside -Recurse -Force -ErrorAction SilentlyContinue
		}
	}
	$tern = Join-Path $dir 'tern.com'
	if (-not (Test-Path -LiteralPath $tern -PathType Leaf)) {
		$tern = Join-Path $dir 'tern.exe'
	}
	Say tern $tern
	Say version (@((Run $tern '--version' 30).Out -split '\r?\n')[0].Trim())
} finally {
	Remove-Item -LiteralPath $work -Recurse -Force -ErrorAction SilentlyContinue
}
"#;

/// [`SERVICE`] for Windows: lets `$key` into
/// `%USERPROFILE%\.ssh\authorized_keys` (the user service's), starts the
/// user service with `$tern remote install --user` unless `$start` says it
/// runs, and reports its host key.
pub(super) const WIN_SERVICE: &str = r#"$dir = Join-Path $env:USERPROFILE '.ssh'
$keys = Join-Path $dir 'authorized_keys'
# The same key may be in already with other options or another comment:
# match its type and blob only.
$words = $key.Trim() -split '\s+'
$found = $false
try {
	if (Test-Path -LiteralPath $keys -PathType Leaf) {
		foreach ($line in [IO.File]::ReadAllLines($keys)) {
			$have = $line.Trim() -split '\s+'
			for ($i = 0; $i -lt $have.Count - 1; $i++) {
				if ($have[$i] -ceq $words[0] -and $have[$i + 1] -ceq $words[1]) {
					$found = $true
				}
			}
		}
	}
} catch {}
if (-not $found) {
	try {
		[void][IO.Directory]::CreateDirectory($dir)
		$text = "$key`n"
		if (Test-Path -LiteralPath $keys -PathType Leaf) {
			$bytes = [IO.File]::ReadAllBytes($keys)
			if ($bytes.Length -gt 0 -and $bytes[-1] -ne 10) {
				$text = "`n$text"
			}
		}
		[IO.File]::AppendAllText($keys, $text, $utf8)
		Say authorized 1
	} catch {
		Say unauthorized $keys
	}
}
Say started $start
if ($start -ne 'running') {
	$ran = Run $tern 'remote install --user' 120
	if ($ran.Code -ne 0) {
		Fail "tern remote install --user failed: $(Last "$($ran.Out)`n$($ran.Err)")"
	}
	foreach ($line in ("$($ran.Out)`n$($ran.Err)" -split '\r?\n')) {
		if ($line.StartsWith('WARNING: ')) {
			Say warning ($line.Substring(9))
		}
	}
}
$ran = Run $tern 'remote host-key --user' 30
if ($ran.Code -eq 0) {
	Say hostkey ($ran.Out.Trim())
} else {
	Say hostkey-error (Last $ran.Err)
}
"#;

/// `value` as one POSIX `sh` word.
pub(super) fn quote(value: &str) -> String {
	format!("'{}'", value.replace('\'', r"'\''"))
}

/// A POSIX `sh` script to feed `/bin/sh -s`: `vars` set (quoted), then
/// `body`.
pub(super) fn sh_text(vars: &[(&str, &str)], body: &str) -> String {
	let mut text = String::new();
	for (name, value) in vars {
		let _ = writeln!(text, "{name}={}", quote(value));
	}
	text.push_str(body);
	text
}

/// `value` as one PowerShell single-quoted string: each quote doubled,
/// the typographic single quotes PowerShell takes for `'` too.
pub(super) fn ps_quote(value: &str) -> String {
	let mut out = String::with_capacity(value.len() + 2);
	out.push('\'');
	for c in value.chars() {
		out.push(c);
		if matches!(c, '\'' | '\u{2018}' | '\u{2019}' | '\u{201a}' | '\u{201b}') {
			out.push(c);
		}
	}
	out.push('\'');
	out
}

/// A Windows script to feed [`bootstrap`]: [`WIN_PRELUDE`], `vars` set
/// (quoted), then `body`.
pub(super) fn ps_text(vars: &[(&str, &str)], body: &str) -> String {
	let mut text = String::from(WIN_PRELUDE);
	for (name, value) in vars {
		let _ = writeln!(text, "${name} = {}", ps_quote(value));
	}
	text.push_str(body);
	text
}

/// The command that has Windows PowerShell run `script`, whichever shell
/// runs the command: `script` encoded (base64 of UTF-16LE), so the
/// command has no quotes, spaces or characters either shell treats
/// specially in it.
pub(super) fn encoded(script: &str) -> String {
	let utf16: Vec<u8> = script.encode_utf16().flat_map(u16::to_le_bytes).collect();
	format!(
		"powershell -NoProfile -NonInteractive -ExecutionPolicy Bypass -EncodedCommand {}",
		STANDARD.encode(utf16)
	)
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn shell_scripts_set_their_values_quoted_first() {
		let text = sh_text(&[("url", "https://x/y?a='1'"), ("sum", "ab")], "echo done\n");
		assert_eq!(text, "url='https://x/y?a='\\''1'\\'''\nsum='ab'\necho done\n");
	}

	#[test]
	fn powershell_literals_double_every_quote_it_takes() {
		assert_eq!(ps_quote("plain"), "'plain'");
		assert_eq!(ps_quote(""), "''");
		assert_eq!(ps_quote("it's $HOME `n"), "'it''s $HOME `n'");
		assert_eq!(ps_quote("a\u{2019}b\u{2018}c"), "'a\u{2019}\u{2019}b\u{2018}\u{2018}c'");
		let text = ps_text(&[("url", "https://x/y?a='1'"), ("sum", "ab")], "Say done 1\n");
		assert!(text.starts_with(WIN_PRELUDE));
		assert!(text.ends_with("$url = 'https://x/y?a=''1'''\n$sum = 'ab'\nSay done 1\n"));
	}

	#[test]
	fn the_powershell_command_decodes_to_its_script() {
		let script = bootstrap(5000);
		assert!(script.contains("New-Object byte[] 5000"));
		let command = encoded(&script);
		let encoded = command
			.strip_prefix(
				"powershell -NoProfile -NonInteractive -ExecutionPolicy Bypass -EncodedCommand ",
			)
			.expect("the command");
		assert!(
			encoded
				.bytes()
				.all(|b| b.is_ascii_alphanumeric() || b"+/=".contains(&b))
		);
		let bytes = STANDARD.decode(encoded).expect("base64");
		assert_eq!(String::from_utf16le(&bytes).expect("UTF-16"), script);
	}
}
