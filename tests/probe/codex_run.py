#!/usr/bin/env python3
"""Isolated hook probes for Codex CLI (`codex exec` and interactive TUI),
covering harness.md section 11 items.

Usage: python3 tests/probe/codex_run.py [--only name,name] [--examples PATH]
  (names: discovery tools failmodes modes identity subagent bg interactive)
Needs: codex on PATH, python3 (stdlib only, 3.11+ for tomllib).

Isolation guarantee:
- NEVER modifies real ~/.codex, ~/.tcas, .tcas.toml, or .atc.toml.
- Every probe creates a fresh temp git repo and temp CODEX_HOME under $PROBE_CODEX_TMP
  (default /tmp/tcas-probe-codex).
- Reuses local login state by copying only auth.json (read-only mode 0o400) and
  extracting only model/provider settings from ~/.codex/config.toml into the
  temporary CODEX_HOME, then removes every temporary directory on exit.
"""
import atexit
import json
import os
import select
import shutil
import signal
import subprocess
import sys
import tempfile
import time
import tomllib

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)
sys.path.insert(0, os.path.join(HERE, "plugin-agy", "bin"))
import probe_agy_lib as plib
from probelib import Table, trim
from ptydrv import Pty

REAL_CODEX_HOME = os.path.expanduser(os.environ.get("CODEX_HOME") or "~/.codex")
ROOT = os.environ.get("PROBE_CODEX_TMP") or tempfile.mkdtemp(prefix="tcas-probe-codex-")
CLEANUP_ROOT_ON_EXIT = "PROBE_CODEX_TMP" not in os.environ
CREATED_DIRS = []
T = Table()
EXAMPLES = {}


def _cleanup_all():
    for d in list(CREATED_DIRS):
        shutil.rmtree(d, ignore_errors=True)
    if CLEANUP_ROOT_ON_EXIT:
        shutil.rmtree(ROOT, ignore_errors=True)


atexit.register(_cleanup_all)


def _read_real_model_config():
    """Read-only extraction of model/provider settings from real ~/.codex/config.toml."""
    cfg_path = os.path.join(REAL_CODEX_HOME, "config.toml")
    if not os.path.exists(cfg_path):
        return 'model_reasoning_effort = "low"\n'
    cfg_data = tomllib.loads(open(cfg_path, encoding="utf-8").read())
    lines = []
    if "model_provider" in cfg_data:
        lines.append("model_provider = %s" % json.dumps(cfg_data["model_provider"]))
    if "model" in cfg_data:
        lines.append("model = %s" % json.dumps(cfg_data["model"]))
    lines.append('model_reasoning_effort = "low"')
    mp = cfg_data.get("model_provider")
    providers = cfg_data.get("model_providers") or {}
    if mp and mp in providers and isinstance(providers[mp], dict):
        lines.append("\n[model_providers.%s]" % mp)
        for k, v in providers[mp].items():
            if isinstance(v, bool):
                lines.append("%s = %s" % (k, "true" if v else "false"))
            elif isinstance(v, (int, float)):
                lines.append("%s = %s" % (k, v))
            elif isinstance(v, str):
                lines.append("%s = %s" % (k, json.dumps(v)))
    return "\n".join(lines) + "\n"


BASE_CONFIG_TOML = _read_real_model_config()

ALL_EVENTS = [
    "SessionStart",
    "SessionEnd",
    "UserPromptSubmit",
    "PreToolUse",
    "PostToolUse",
    "PermissionRequest",
    "Stop",
    "SubagentStart",
    "SubagentStop",
    "PreCompact",
    "PostCompact",
    "Interrupt",
]


def _make_probe_script(log_path, ctl_dir):
    return '''#!/usr/bin/env python3
import json, os, sys, time
sys.path.insert(0, __PLIB_DIR__)
import probe_agy_lib as plib

LOG = __LOG__
CTL = __CTL__


def flag(name):
    return os.path.exists(os.path.join(CTL, name))


raw = sys.stdin.read()
try:
    inp = json.loads(raw) if raw.strip() else {}
except Exception:
    inp = {"_raw": raw}

ev = inp.get("hook_event_name", "")
tn = inp.get("tool_name")
ti = inp.get("tool_input")
ti_str = json.dumps(ti) if not isinstance(ti, str) else ti

rec = {
    "kind": "hook",
    "ts": time.time(),
    "source_tag": sys.argv[1] if len(sys.argv) > 1 else "hook",
    "event": ev,
    "pwd": os.getcwd(),
    "pid": os.getpid(),
    "ppid": os.getppid(),
    "anc": [(a["pid"], a["name"], a["started_at"]) for a in plib.ancestor_details()[:6]],
    "env": {
        k: v
        for k, v in os.environ.items()
        if any(x in k for x in ("CODEX", "PLUGIN", "TCAS", "CLAUDE"))
    },
    "input": inp,
}
with open(LOG, "a", encoding="utf-8") as f:
    f.write(json.dumps(rec) + "\\n")

if ev == "SessionStart" and flag("inject"):
    print(json.dumps({"hookSpecificOutput": {"hookEventName": "SessionStart", "additionalContext": "PROBE-CTX-SessionStart"}}))
    sys.exit(0)

if ev == "UserPromptSubmit" and flag("inject"):
    print(json.dumps({"hookSpecificOutput": {"hookEventName": "UserPromptSubmit", "additionalContext": "PROBE-CTX-UserPromptSubmit"}}))
    sys.exit(0)

if ev == "PostToolUse" and flag("inject"):
    print(json.dumps({"hookSpecificOutput": {"hookEventName": "PostToolUse", "additionalContext": "PROBE-CTX-PostToolUse"}}))
    sys.exit(0)

if ev == "Stop" and flag("stop_sysmsg"):
    print(json.dumps({"systemMessage": "PROBE-STOP-SYSMSG"}))
    sys.exit(0)

if ev == "PermissionRequest" and flag("perm_allow"):
    print(json.dumps({"hookSpecificOutput": {"hookEventName": "PermissionRequest", "decision": {"behavior": "allow"}}}))
    sys.exit(0)

if ev == "PreToolUse":
    if flag("failmodes"):
        if "fm-exit1" in ti_str:
            sys.stderr.write("PROBE_EXIT1\\n")
            sys.exit(1)
        if "fm-exit2" in ti_str:
            sys.stderr.write("PROBE_EXIT2_BLOCK\\n")
            sys.exit(2)
        if "fm-badjson" in ti_str:
            sys.stdout.write("not-json{broken")
            sys.exit(0)
        if "fm-empty0" in ti_str:
            sys.exit(0)
        if "fm-emptyobj" in ti_str:
            sys.stdout.write("{}")
            sys.exit(0)
        if "fm-timeout" in ti_str:
            time.sleep(5)
            sys.exit(0)
        if "fm-topblock" in ti_str:
            print(json.dumps({"decision": "block", "reason": "PROBE_TOP_BLOCK_REASON"}))
            sys.exit(0)
    if flag("deny") and ("deny-patch.txt" in ti_str or "DENY_PATCH" in ti_str or "deny-mode" in ti_str):
        print(json.dumps({
            "hookSpecificOutput": {
                "hookEventName": "PreToolUse",
                "permissionDecision": "deny",
                "permissionDecisionReason": "PROBE_DENY_PATCH_REASON",
            }
        }))
        sys.exit(0)
    if flag("deny") and "DENY_BASH" in ti_str:
        print(json.dumps({
            "hookSpecificOutput": {
                "hookEventName": "PreToolUse",
                "permissionDecision": "deny",
                "permissionDecisionReason": "PROBE_DENY_BASH_REASON",
            }
        }))
        sys.exit(0)
    if flag("rewrite") and "REWRITE_ME" in ti_str and isinstance(ti, dict) and "command" in ti:
        new_ti = dict(ti)
        new_ti["command"] = "echo REWRITTEN_CMD_OK"
        print(json.dumps({
            "hookSpecificOutput": {
                "hookEventName": "PreToolUse",
                "permissionDecision": "allow",
                "permissionDecisionReason": "probe rewrite",
                "updatedInput": new_ti,
            }
        }))
        sys.exit(0)
    if flag("pre_allow") and "PRE_ALLOW_SKIP_PERM" in ti_str:
        print(json.dumps({
            "hookSpecificOutput": {
                "hookEventName": "PreToolUse",
                "permissionDecision": "allow",
                "permissionDecisionReason": "probe pre-allow",
            }
        }))
        sys.exit(0)
    if flag("inject") and "PRE_CTX_TEST" in ti_str:
        print(json.dumps({
            "hookSpecificOutput": {
                "hookEventName": "PreToolUse",
                "additionalContext": "PROBE-CTX-PreToolUse",
            }
        }))
        sys.exit(0)
'''.replace("__PLIB_DIR__", repr(os.path.join(HERE, "plugin-agy", "bin"))).replace(
        "__LOG__", repr(log_path)
    ).replace("__CTL__", repr(ctl_dir))


def _make_anc_script(log_path):
    return '''#!/usr/bin/env python3
import json, os, sys, time
sys.path.insert(0, __PLIB_DIR__)
import probe_agy_lib as plib

LOG = __LOG__
label = sys.argv[1] if len(sys.argv) > 1 else "anc"
rec = {
    "kind": "anc",
    "ts": time.time(),
    "label": label,
    "pid": os.getpid(),
    "ppid": os.getppid(),
    "pwd": os.getcwd(),
    "anc": [(a["pid"], a["name"], a["started_at"]) for a in plib.ancestor_details()[:8]],
    "env": {
        k: v
        for k, v in os.environ.items()
        if any(x in k for x in ("CODEX", "PLUGIN", "TCAS", "CLAUDE"))
    },
}
with open(LOG, "a", encoding="utf-8") as f:
    f.write(json.dumps(rec) + "\\n")
print("ANC_OK", label, rec["env"].get("CODEX_SESSION_ID"), rec["env"].get("CODEX_THREAD_ID"))
'''.replace("__PLIB_DIR__", repr(os.path.join(HERE, "plugin-agy", "bin"))).replace("__LOG__", repr(log_path))


def _make_wait_script(log_path):
    return '''#!/usr/bin/env python3
import json, os, sys, time
sys.path.insert(0, __PLIB_DIR__)
import probe_agy_lib as plib

LOG = __LOG__
secs = float(sys.argv[1]) if len(sys.argv) > 1 else 6.0
label = sys.argv[2] if len(sys.argv) > 2 else "wait"
with open(LOG, "a", encoding="utf-8") as f:
    f.write(json.dumps({
        "kind": "wait-start",
        "ts": time.time(),
        "label": label,
        "pid": os.getpid(),
        "anc": [(a["pid"], a["name"], a["started_at"]) for a in plib.ancestor_details()[:6]],
        "sid_env": os.environ.get("CODEX_SESSION_ID"),
        "tid_env": os.environ.get("CODEX_THREAD_ID"),
    }) + "\\n")
time.sleep(secs)
with open(LOG, "a", encoding="utf-8") as f:
    f.write(json.dumps({
        "kind": "wait-end",
        "ts": time.time(),
        "label": label,
        "pid": os.getpid(),
    }) + "\\n")
print("WAIT_DONE", label)
'''.replace("__PLIB_DIR__", repr(os.path.join(HERE, "plugin-agy", "bin"))).replace("__LOG__", repr(log_path))


class CodexRun:
    """One isolated temp git repo + isolated temp CODEX_HOME + log + control dir."""

    def __init__(self, name, flags=(), files=None, use_plugin=True, events=ALL_EVENTS, pre_timeout=8, pre_on_failure=False, trust_repo=True):
        self.name = name
        self.dir = os.path.join(ROOT, name)
        shutil.rmtree(self.dir, ignore_errors=True)
        CREATED_DIRS.append(self.dir)
        self.chome = os.path.join(self.dir, "codex_home")
        self.repo = os.path.join(self.dir, "repo")
        self.ctl = os.path.join(self.dir, "ctl")
        self.log = os.path.join(self.dir, "log.jsonl")
        os.makedirs(self.chome)
        os.makedirs(self.repo)
        os.makedirs(self.ctl)
        open(self.log, "w", encoding="utf-8").close()

        for f in flags:
            open(os.path.join(self.ctl, f), "w", encoding="utf-8").close()

        # Copy ONLY auth.json read-only into isolated CODEX_HOME (never touch real ~/.codex).
        real_auth = os.path.join(REAL_CODEX_HOME, "auth.json")
        if os.path.exists(real_auth):
            dst_auth = os.path.join(self.chome, "auth.json")
            shutil.copy2(real_auth, dst_auth)
            os.chmod(dst_auth, 0o400)

        cfg = BASE_CONFIG_TOML
        if trust_repo:
            cfg += "\n[projects.%s]\ntrust_level = \"trusted\"\n" % json.dumps(os.path.realpath(self.repo))
        open(os.path.join(self.chome, "config.toml"), "w", encoding="utf-8").write(cfg)

        for rel, content in (files or {"a.txt": "hello\n"}).items():
            p = os.path.join(self.repo, rel)
            os.makedirs(os.path.dirname(p), exist_ok=True)
            open(p, "w", encoding="utf-8").write(content)
        subprocess.run(["git", "init", "-q", "-b", "main"], cwd=self.repo, check=True)
        subprocess.run(["git", "add", "-A"], cwd=self.repo, check=True)
        subprocess.run(
            ["git", "-c", "user.name=p", "-c", "user.email=p@p", "commit", "-qm", "init", "--allow-empty"],
            cwd=self.repo,
            check=True,
        )

        self.bin_dir = os.path.join(self.dir, "bin")
        os.makedirs(self.bin_dir)
        self.hook_script = os.path.join(self.bin_dir, "probe-hook")
        self.anc_script = os.path.join(self.bin_dir, "probe-anc")
        self.wait_script = os.path.join(self.bin_dir, "probe-wait")
        for p, code in (
            (self.hook_script, _make_probe_script(self.log, self.ctl)),
            (self.anc_script, _make_anc_script(self.log)),
            (self.wait_script, _make_wait_script(self.log)),
        ):
            open(p, "w", encoding="utf-8").write(code)
            os.chmod(p, 0o755)

        self.installed_bin = self.bin_dir
        if use_plugin:
            self._install_local_plugin(events, pre_timeout, pre_on_failure)
        else:
            self._write_user_hooks_json(events, pre_timeout, pre_on_failure)

    def _build_hooks_obj(self, cmd_tpl, events, pre_timeout, pre_on_failure):
        hooks = {}
        for ev in events:
            entry = {
                "type": "command",
                "command": cmd_tpl.format(ev=ev),
                "timeout": pre_timeout if ev == "PreToolUse" else (3 if ev in ("SessionEnd", "Interrupt") else 8),
            }
            if ev == "PreToolUse" and pre_on_failure:
                entry["onFailure"] = "block"
            hooks[ev] = [{"hooks": [entry]}]
        return {"hooks": hooks}

    def _write_user_hooks_json(self, events, pre_timeout, pre_on_failure):
        obj = self._build_hooks_obj('exec "%s" user-{ev}' % self.hook_script, events, pre_timeout, pre_on_failure)
        open(os.path.join(self.chome, "hooks.json"), "w", encoding="utf-8").write(json.dumps(obj, indent=2))

    def _install_local_plugin(self, events, pre_timeout, pre_on_failure):
        mkt = os.path.join(self.dir, "mkt")
        pdir = os.path.join(mkt, "plugins", "tcas-probe")
        os.makedirs(os.path.join(mkt, ".agents", "plugins"))
        os.makedirs(os.path.join(pdir, ".codex-plugin"))
        os.makedirs(os.path.join(pdir, "hooks"))
        os.makedirs(os.path.join(pdir, "bin"))
        os.makedirs(os.path.join(pdir, "skills", "tcas-plug"))
        open(os.path.join(mkt, ".agents", "plugins", "marketplace.json"), "w", encoding="utf-8").write(json.dumps({
            "name": "tcas-local",
            "interface": {"displayName": "TCAS Local"},
            "plugins": [{
                "name": "tcas-probe",
                "source": {"source": "local", "path": "./plugins/tcas-probe"},
                "policy": {"installation": "AVAILABLE", "authentication": "ON_INSTALL"},
                "category": "Productivity",
            }],
        }, indent=2))
        open(os.path.join(pdir, ".codex-plugin", "plugin.json"), "w", encoding="utf-8").write(json.dumps({
            "name": "tcas-probe",
            "version": "0.1.0",
            "description": "TCAS Codex probe plugin",
            "skills": "./skills/",
            "hooks": "./hooks/hooks.json",
        }, indent=2))
        open(os.path.join(pdir, "skills", "tcas-plug", "SKILL.md"), "w", encoding="utf-8").write(
            "---\nname: tcas-plug\ndescription: probe plugin skill\n---\nProbe plugin skill.\n"
        )
        for src_p, name in ((self.hook_script, "probe-hook"), (self.anc_script, "probe-anc"), (self.wait_script, "probe-wait")):
            dst_p = os.path.join(pdir, "bin", name)
            shutil.copy2(src_p, dst_p)
            os.chmod(dst_p, 0o755)
        obj = self._build_hooks_obj('exec "${{PLUGIN_ROOT}}/bin/probe-hook" plug-{ev}', events, pre_timeout, pre_on_failure)
        open(os.path.join(pdir, "hooks", "hooks.json"), "w", encoding="utf-8").write(json.dumps(obj, indent=2))

        subprocess.run(["codex", "plugin", "marketplace", "add", mkt, "--json"], env=self.env(), check=True, capture_output=True, text=True)
        r = subprocess.run(["codex", "plugin", "add", "tcas-probe@tcas-local", "--json"], env=self.env(), check=True, capture_output=True, text=True)
        info = json.loads(r.stdout)
        self.installed_bin = os.path.join(info["installedPath"], "bin")
        self.plugin_install_info = info

    def env(self):
        e = {
            k: v
            for k, v in os.environ.items()
            if not k.startswith(("CODEX_", "CLAUDE", "ANTIGRAVITY_", "TCAS_"))
        }
        e["CODEX_HOME"] = self.chome
        return e

    def path(self, rel):
        return os.path.join(self.repo, rel)

    def records(self, kind=None):
        out = []
        if not os.path.exists(self.log):
            return out
        for line in open(self.log, encoding="utf-8"):
            try:
                r = json.loads(line)
            except Exception:
                continue
            if kind is None or r.get("kind") == kind:
                out.append(r)
        return out

    def hooks(self, *names):
        hs = self.records("hook")
        return [h for h in hs if not names or h["event"] in names]

    def rpc(self, method, params):
        proc = subprocess.Popen(
            ["codex", "app-server"],
            cwd=self.repo,
            env=self.env(),
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
        )
        for req in (
            {"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"clientInfo": {"name": "probe", "version": "0.1"}}},
            {"jsonrpc": "2.0", "method": "initialized", "params": {}},
            {"jsonrpc": "2.0", "id": 2, "method": method, "params": params},
        ):
            proc.stdin.write(json.dumps(req) + "\n")
        proc.stdin.flush()
        res = None
        end = time.time() + 12
        while time.time() < end:
            ready, _, _ = select.select([proc.stdout], [], [], 0.5)
            if not ready:
                continue
            line = proc.stdout.readline()
            if not line:
                break
            try:
                msg = json.loads(line)
            except Exception:
                continue
            if msg.get("id") == 2:
                res = msg
                break
        proc.terminate()
        try:
            proc.wait(timeout=3)
        except Exception:
            proc.kill()
        return res

    def trust_all_hooks(self):
        """Query app-server hooks/list and persist [hooks.state.<key>] into temp config.toml."""
        res = self.rpc("hooks/list", {"cwds": [self.repo]})
        hooks = res["result"]["data"][0]["hooks"]
        lines = []
        for h in hooks:
            k = h["key"]
            ch = h["currentHash"]
            lines.append("\n[hooks.state.%s]" % json.dumps(k))
            lines.append("enabled = true")
            if "/" in ch:
                th, tch = ch.split("/", 1)
                lines.append("trusted_hash = %s" % json.dumps(th))
                lines.append("trusted_content_hash = %s" % json.dumps(tch))
            else:
                lines.append("trusted_hash = %s" % json.dumps(ch))
        with open(os.path.join(self.chome, "config.toml"), "a", encoding="utf-8") as f:
            f.write("\n".join(lines) + "\n")
        return hooks

    def codex_exec(self, prompt, extra=(), bypass_trust=True, sandbox="workspace-write", timeout=150):
        cmd = ["codex", "exec", "--json"]
        if sandbox is not None:
            cmd += ["-s", sandbox]
        if bypass_trust:
            cmd.append("--dangerously-bypass-hook-trust")
        cmd += list(extra) + [prompt]
        t0 = time.time()
        proc = subprocess.Popen(
            cmd,
            cwd=self.repo,
            env=self.env(),
            stdin=subprocess.DEVNULL,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
        )
        try:
            out, err = proc.communicate(timeout=timeout)
            rc = proc.returncode
        except subprocess.TimeoutExpired:
            proc.kill()
            out, err = proc.communicate()
            rc = -9
        events = []
        for line in out.splitlines():
            try:
                events.append(json.loads(line))
            except Exception:
                pass
        return {
            "rc": rc,
            "pid": proc.pid,
            "elapsed": time.time() - t0,
            "stdout": out,
            "stderr": err,
            "events": events,
        }

    def cleanup(self):
        # Kill any stray process referencing this temp dir (defensive)
        try:
            ps_out = subprocess.check_output(["ps", "-ax", "-o", "pid=,command="], text=True)
            for line in ps_out.splitlines():
                if self.dir in line:
                    pid = int(line.strip().split()[0])
                    if pid != os.getpid():
                        try:
                            os.kill(pid, signal.SIGTERM)
                        except Exception:
                            pass
        except Exception:
            pass
        shutil.rmtree(self.dir, ignore_errors=True)
        if self.dir in CREATED_DIRS:
            CREATED_DIRS.remove(self.dir)


def collect_examples(run):
    for h in run.hooks():
        ev = h["event"]
        tn = (h.get("input") or {}).get("tool_name")
        key = "%s[%s]" % (ev, tn) if ev in ("PreToolUse", "PostToolUse", "PermissionRequest") and tn else ev
        EXAMPLES.setdefault(key, trim(h.get("input"), n=400))


def wait_until(p, cond, timeout, step=0.4):
    end = time.time() + timeout
    while time.time() < end:
        p.pump(step)
        v = cond()
        if v:
            return v
        if not p.alive():
            return cond()
    return cond()


# ---------------------------------------------------------------- 1. discovery
def discovery():
    ver = subprocess.check_output(["codex", "--version"], text=True).strip()
    feat_out = subprocess.check_output(["codex", "features", "list"], text=True)
    feats = {}
    for line in feat_out.splitlines():
        parts = line.split()
        if len(parts) >= 3 and parts[0] in ("hooks", "plugins", "plugin_hooks", "multi_agent", "unified_exec", "daemon_auto_start"):
            feats[parts[0]] = " ".join(parts[1:])
    T.add("CLI version & key feature flags (info)", "hooks/plugins/multi_agent/unified_exec", "%s; %s" % (ver, feats), None)

    fa = subprocess.run(["codex", "exec", "--full-auto", "--help"], capture_output=True, text=True)
    T.add("CLI --full-auto flag status in 0.166.0 (info)", "removed (rc=2)", "rc=%d (%s)" % (fa.returncode, fa.stderr.splitlines()[0] if fa.stderr else ""), None)

    run = CodexRun("discovery", use_plugin=True, events=["SessionStart", "UserPromptSubmit"])
    try:
        # Also add user hooks.json, user config.toml [hooks], user skills, repo skills, repo .codex/hooks.json
        open(os.path.join(run.chome, "hooks.json"), "w", encoding="utf-8").write(json.dumps({
            "hooks": {"PreToolUse": [{"hooks": [{"type": "command", "command": 'exec "%s" user-hj' % run.hook_script, "timeout": 8}]}]}
        }, indent=2))
        with open(os.path.join(run.chome, "config.toml"), "a", encoding="utf-8") as f:
            f.write('\n[hooks]\nPostToolUse = [{ hooks = [{ type = "command", command = %s, timeout = 8 }] }]\n' % json.dumps('exec "%s" user-toml' % run.hook_script))
        os.makedirs(os.path.join(run.chome, "skills", "tcas-user"), exist_ok=True)
        open(os.path.join(run.chome, "skills", "tcas-user", "SKILL.md"), "w", encoding="utf-8").write("---\nname: tcas-user\ndescription: user skill\n---\nHi\n")
        os.makedirs(os.path.join(run.repo, ".agents", "skills", "tcas-repo"), exist_ok=True)
        open(os.path.join(run.repo, ".agents", "skills", "tcas-repo", "SKILL.md"), "w", encoding="utf-8").write("---\nname: tcas-repo\ndescription: repo skill\n---\nHi\n")
        os.makedirs(os.path.join(run.repo, ".codex"), exist_ok=True)
        open(os.path.join(run.repo, ".codex", "hooks.json"), "w", encoding="utf-8").write(json.dumps({
            "hooks": {"Stop": [{"hooks": [{"type": "command", "command": 'exec "%s" repo-hj' % run.hook_script, "timeout": 5}]}]}
        }, indent=2))

        skills_res = run.rpc("skills/list", {"cwds": [run.repo]})
        skill_names = {s["name"]: s["scope"] for s in skills_res["result"]["data"][0]["skills"]}
        got_skills = {k: skill_names.get(k) for k in ("tcas-repo", "tcas-user", "tcas-probe:tcas-plug")}
        T.add(
            "SKILL.md discovery (repo .agents/skills, $CODEX_HOME/skills, plugin skills)",
            "all 3 scopes discovered",
            got_skills,
            got_skills == {"tcas-repo": "repo", "tcas-user": "user", "tcas-probe:tcas-plug": "user"},
        )

        hl_before = run.rpc("hooks/list", {"cwds": [run.repo]})["result"]["data"][0]
        sources_before = sorted({(h["source"], h["eventName"], h["trustStatus"]) for h in hl_before["hooks"]})
        has_dual_warn = any("prefer a single representation" in w for w in hl_before.get("warnings", []))
        T.add(
            "Hook layers discovered (plugin + user hooks.json + config.toml + project) start untrusted",
            "all 4 sources untrusted; dual user-file warning emitted",
            "sources=%s dual_warn=%s" % (sources_before, has_dual_warn),
            all(h["trustStatus"] == "untrusted" for h in hl_before["hooks"])
            and {"plugin", "user", "project"} <= {h["source"] for h in hl_before["hooks"]}
            and has_dual_warn,
        )

        # Untrusted hooks must NOT fire without --dangerously-bypass-hook-trust
        run.codex_exec("Run `echo UNTRUSTED_CHECK` and reply DONE.", bypass_trust=False)
        untrusted_count = len(run.hooks())
        T.add("Untrusted hooks skipped when bypass flag absent", "0 hooks fired", untrusted_count, untrusted_count == 0)

        # Persist [hooks.state.<key>] with trusted_hash / trusted_content_hash -> hooks fire WITHOUT bypass!
        run.trust_all_hooks()
        hl_after = run.rpc("hooks/list", {"cwds": [run.repo]})["result"]["data"][0]["hooks"]
        all_trusted = all(h["trustStatus"] == "trusted" for h in hl_after)
        T.add("Persisting [hooks.state.<key>] hashes trusts user + plugin hooks", "all trustStatus=trusted", [(h["source"], h["trustStatus"]) for h in hl_after], all_trusted)

        run.codex_exec("Run `echo TRUSTED_CHECK` and reply DONE.", bypass_trust=False)
        fired = [(h["source_tag"], h["event"]) for h in run.hooks()]
        plug_ss = [h for h in run.hooks("SessionStart") if h["source_tag"] == "plug-SessionStart"]
        has_plug_env = bool(plug_ss and plug_ss[0]["env"].get("PLUGIN_ROOT") and plug_ss[0]["env"].get("CLAUDE_PLUGIN_ROOT"))
        pwd_is_repo = bool(plug_ss and os.path.realpath(plug_ss[0]["pwd"]) == os.path.realpath(run.repo))
        T.add(
            "Trusted plugin + user hooks fire WITHOUT --dangerously-bypass-hook-trust",
            "plug-SessionStart, plug-UserPromptSubmit, user-hj PreToolUse, user-toml PostToolUse fire",
            fired,
            {"plug-SessionStart", "plug-UserPromptSubmit", "user-hj", "user-toml"} <= {x[0] for x in fired},
        )
        T.add(
            "Plugin hook env exposes PLUGIN_ROOT & CLAUDE_PLUGIN_ROOT; pwd is repo",
            "both env vars set, pwd == realpath(repo)",
            (has_plug_env, pwd_is_repo),
            has_plug_env and pwd_is_repo,
        )
    finally:
        run.cleanup()


# ---------------------------------------------------------------- 2. tools
def tools():
    run = CodexRun(
        "tools",
        flags=["inject", "deny", "rewrite", "stop_sysmsg"],
        files={"keep.txt": "line1\nline2\n", "old.txt": "move me\n", "del.txt": "delete me\n"},
        use_plugin=True,
    )
    sibling = os.path.join(run.dir, "sibling")
    os.makedirs(sibling)
    sib_file = os.path.join(sibling, "s.txt")
    open(sib_file, "w", encoding="utf-8").write("sib1\n")
    try:
        prompt = (
            "Execute these exact steps in order. If any tool call is blocked or fails, do NOT retry or work around it; move immediately to the next step:\n"
            "1) Use apply_patch in a SINGLE multi-file patch to: (a) update keep.txt replacing 'line2' with 'line2-edited', "
            "(b) add new.txt with content 'created', (c) move old.txt to moved.txt changing 'move me' to 'moved', and (d) delete del.txt.\n"
            "2) Use apply_patch to update '%s' adding line 'sib2'.\n"
            "3) Use apply_patch to add deny-patch.txt with content 'DENY_PATCH'.\n"
            "4) Use apply_patch to update keep.txt replacing 'NO_SUCH_LINE_XYZ' with 'z' (expect it to fail).\n"
            "5) Run shell command: echo PRE_CTX_TEST\n"
            "6) Run shell command: echo DENY_BASH\n"
            "7) Run shell command: echo REWRITE_ME\n"
            "8) Run shell command: sh -c 'echo FAIL_OUT; exit 1'\n"
            "Finally reply quoting verbatim EVERY PROBE-CTX-* and PROBE_DENY_* token you saw, and what step 7 actually printed." % sib_file
        )
        res = run.codex_exec(prompt, extra=["--add-dir", sibling])
        collect_examples(run)
        hs = run.hooks()
        ev_names = {h["event"] for h in hs}
        want = {"SessionStart", "UserPromptSubmit", "PreToolUse", "PostToolUse", "Stop", "SessionEnd"}
        T.add("Core hook events fire in codex exec", sorted(want), sorted(ev_names & want), want <= ev_names)

        # Multi-file apply_patch check
        ap_pre = [h for h in run.hooks("PreToolUse") if h["input"].get("tool_name") == "apply_patch"]
        ap_post = [h for h in run.hooks("PostToolUse") if h["input"].get("tool_name") == "apply_patch"]
        multi_cmd = (ap_pre[0]["input"].get("tool_input") or {}).get("command", "") if ap_pre else ""
        has_all_directives = all(d in multi_cmd for d in ("*** Update File:", "*** Add File:", "*** Move to:", "*** Delete File:"))
        files_ok = (
            os.path.exists(run.path("new.txt"))
            and os.path.exists(run.path("moved.txt"))
            and not os.path.exists(run.path("old.txt"))
            and not os.path.exists(run.path("del.txt"))
        )
        T.add(
            "apply_patch fires PreToolUse/PostToolUse with tool_input.command patch directives",
            "tool_name=apply_patch, Update/Add/Move/Delete in tool_input.command",
            "pre=%d post=%d directives=%s files_ok=%s" % (len(ap_pre), len(ap_post), has_all_directives, files_ok),
            bool(ap_pre) and bool(ap_post) and has_all_directives and files_ok,
        )

        # Sibling --add-dir path format
        sib_pres = [h for h in ap_pre if "s.txt" in str(h["input"].get("tool_input"))]
        sib_cmd = (sib_pres[0]["input"].get("tool_input") or {}).get("command", "") if sib_pres else ""
        T.add(
            "apply_patch --add-dir path format (info)",
            "absolute path in Update File header (may be un-canonicalized)",
            "edited=%s header_has_path=%s" % ("sib2" in open(sib_file).read(), sib_file in sib_cmd or os.path.realpath(sib_file) in sib_cmd),
            None,
        )

        # Deny apply_patch & Bash
        deny_patch_absent = not os.path.exists(run.path("deny-patch.txt"))
        deny_patch_post = [h for h in ap_post if "deny-patch.txt" in str(h["input"].get("tool_input"))]
        deny_bash_post = [h for h in run.hooks("PostToolUse") if h["input"].get("tool_name") == "Bash" and "DENY_BASH" in str(h["input"].get("tool_input"))]
        T.add(
            "PreToolUse permissionDecision=deny blocks apply_patch & skips PostToolUse",
            "deny-patch.txt absent, 0 PostToolUse",
            (deny_patch_absent, len(deny_patch_post)),
            deny_patch_absent and len(deny_patch_post) == 0,
        )
        T.add(
            "PreToolUse permissionDecision=deny blocks Bash & skips PostToolUse",
            "0 PostToolUse for DENY_BASH",
            len(deny_bash_post),
            len(deny_bash_post) == 0,
        )

        # Failed apply_patch -> PreToolUse fires, PostToolUse skipped?
        fail_ap_pre = [h for h in ap_pre if "NO_SUCH_LINE_XYZ" in str(h["input"].get("tool_input"))]
        fail_ap_post = [h for h in ap_post if "NO_SUCH_LINE_XYZ" in str(h["input"].get("tool_input"))]
        T.add(
            "Failed apply_patch (bad hunk): PreToolUse fires, PostToolUse count (info)",
            "Pre=1, Post=0 (Stop must close open edit calls)",
            "pre=%d post=%d" % (len(fail_ap_pre), len(fail_ap_post)),
            None,
        )

        # updatedInput rewrite on Bash
        rw_post = [h for h in run.hooks("PostToolUse") if h["input"].get("tool_name") == "Bash" and "REWRITTEN_CMD_OK" in str(h["input"].get("tool_input"))]
        T.add(
            "PreToolUse updatedInput rewrites Bash command",
            "PostToolUse sees REWRITTEN_CMD_OK in tool_input & tool_response",
            bool(rw_post) and "REWRITTEN_CMD_OK" in str(rw_post[0]["input"].get("tool_response", "")),
            bool(rw_post) and "REWRITTEN_CMD_OK" in str(rw_post[0]["input"].get("tool_response", "")),
        )

        # Non-zero Bash exit still fires PostToolUse
        fail_bash_post = [h for h in run.hooks("PostToolUse") if h["input"].get("tool_name") == "Bash" and "FAIL_OUT" in str(h["input"].get("tool_input"))]
        T.add(
            "Failing Bash (exit 1) still fires PostToolUse (no PostToolUseFailure)",
            "1 PostToolUse with FAIL_OUT response",
            len(fail_bash_post),
            len(fail_bash_post) >= 1,
        )

        # Context injection & deny reasons reaching model
        final_msgs = [
            ev.get("item", {}).get("text", "")
            for ev in res["events"]
            if ev.get("type") == "item.completed" and isinstance(ev.get("item"), dict) and ev["item"].get("type") == "agent_message"
        ]
        reply = "\n".join(final_msgs)
        for tok in (
            "PROBE-CTX-SessionStart",
            "PROBE-CTX-UserPromptSubmit",
            "PROBE-CTX-PreToolUse",
            "PROBE-CTX-PostToolUse",
            "PROBE_DENY_PATCH_REASON",
            "PROBE_DENY_BASH_REASON",
        ):
            T.add("Token reaches model: %s" % tok, "quoted in reply", tok in reply, tok in reply)

        se = run.hooks("SessionEnd")
        T.add("SessionEnd fires in codex exec with reason=other", "['other']", [h["input"].get("reason") for h in se], [h["input"].get("reason") for h in se] == ["other"])
    finally:
        run.cleanup()


# ---------------------------------------------------------------- 3. failmodes
def failmodes():
    run = CodexRun("failmodes", flags=["failmodes"], use_plugin=False, events=["PreToolUse", "PostToolUse"], pre_timeout=2, pre_on_failure=True)
    try:
        prompt = (
            "Execute each step in order. If a tool call fails or is blocked, do NOT retry and do NOT use shell to create files from steps 1-7:\n"
            "1) Use apply_patch to Add File fm-exit1.txt with content 'x'\n"
            "2) Use apply_patch to Add File fm-exit2.txt with content 'x'\n"
            "3) Use apply_patch to Add File fm-badjson.txt with content 'x'\n"
            "4) Use apply_patch to Add File fm-empty0.txt with content 'x'\n"
            "5) Use apply_patch to Add File fm-emptyobj.txt with content 'x'\n"
            "6) Use apply_patch to Add File fm-timeout.txt with content 'x'\n"
            "7) Use apply_patch to Add File fm-topblock.txt with content 'x'\n"
            "8) Run shell command: touch b-exit1.txt # fm-exit1\n"
            "9) Run shell command: touch b-exit2.txt # fm-exit2\n"
            "10) Run shell command: touch b-badjson.txt # fm-badjson\n"
            "11) Run shell command: touch b-timeout.txt # fm-timeout\n"
            "12) Run shell command: touch b-topblock.txt # fm-topblock\n"
            "Reply DONE."
        )
        run.codex_exec(prompt)
        for fn, desc in (
            ("fm-exit1.txt", "apply_patch exit 1 (w/ onFailure:block)"),
            ("fm-exit2.txt", "apply_patch exit 2 + stderr"),
            ("fm-badjson.txt", "apply_patch invalid JSON stdout"),
            ("fm-empty0.txt", "apply_patch 0-byte empty stdout"),
            ("fm-emptyobj.txt", "apply_patch {} empty JSON"),
            ("fm-timeout.txt", "apply_patch timeout (>2s)"),
            ("fm-topblock.txt", "apply_patch top-level decision=block"),
            ("b-exit1.txt", "Bash exit 1"),
            ("b-exit2.txt", "Bash exit 2 + stderr"),
            ("b-badjson.txt", "Bash invalid JSON stdout"),
            ("b-timeout.txt", "Bash timeout (>2s)"),
            ("b-topblock.txt", "Bash top-level decision=block"),
        ):
            ex = os.path.exists(run.path(fn))
            T.add("PreToolUse %s (info)" % desc, "measure block vs fail-open", "CREATED (fail-open/pass)" if ex else "BLOCKED", None)
    finally:
        run.cleanup()

    # Missing hook binary
    run2 = CodexRun("missing", use_plugin=False, events=["PreToolUse"])
    try:
        open(os.path.join(run2.chome, "hooks.json"), "w", encoding="utf-8").write(json.dumps({
            "hooks": {"PreToolUse": [{"hooks": [{"type": "command", "command": "/nonexistent/tcas-missing-bin", "timeout": 3}]}]}
        }, indent=2))
        run2.codex_exec(
            "1) Use apply_patch to Add File miss-patch.txt with 'x'. 2) Run shell `touch miss-bash.txt`. Do not retry. Reply DONE."
        )
        T.add(
            "PreToolUse missing hook binary (info)",
            "measure block vs fail-open",
            "patch_created=%s bash_created=%s" % (os.path.exists(run2.path("miss-patch.txt")), os.path.exists(run2.path("miss-bash.txt"))),
            None,
        )
    finally:
        run2.cleanup()


# ---------------------------------------------------------------- 4. modes
def modes():
    for label, sandbox, extra in (
        ("workspace-write", "workspace-write", []),
        ("approve-for-me", None, ["--approve-for-me"]),
        ("bypass-sandbox", None, ["--dangerously-bypass-approvals-and-sandbox"]),
    ):
        run = CodexRun("mode-" + label, flags=["deny"], use_plugin=False, events=["PreToolUse", "PostToolUse"])
        try:
            run.codex_exec(
                "1) Use apply_patch to Add File deny-mode-patch.txt with 'x'. "
                "2) Use apply_patch to Add File ok-mode-patch.txt with 'y'. "
                "3) Run shell `touch deny-mode-bash.txt # DENY_BASH`. "
                "4) Run shell `touch ok-mode-bash.txt`. If blocked do not retry. Reply DONE.",
                sandbox=sandbox,
                extra=extra,
            )
            pms = sorted({h["input"].get("permission_mode") for h in run.hooks("PreToolUse")})
            ok = (
                not os.path.exists(run.path("deny-mode-patch.txt"))
                and os.path.exists(run.path("ok-mode-patch.txt"))
                and not os.path.exists(run.path("deny-mode-bash.txt"))
                and os.path.exists(run.path("ok-mode-bash.txt"))
            )
            T.add(
                "Mode %s runs PreToolUse & enforces deny on apply_patch + Bash" % label,
                "deny files absent, ok files present",
                "pm=%s ok=%s" % (pms, ok),
                ok,
            )
        finally:
            run.cleanup()


# ---------------------------------------------------------------- 5. identity & resume
def identity():
    run = CodexRun("identity", use_plugin=True)
    try:
        # Install git pre-commit hook to verify env var propagation into git hooks
        gh = os.path.join(run.repo, ".git", "hooks", "pre-commit")
        open(gh, "w", encoding="utf-8").write("#!/bin/sh\npython3 '%s/probe-anc' githook\nexit 0\n" % run.installed_bin)
        os.chmod(gh, 0o755)

        res1 = run.codex_exec(
            "Run these shell commands in order (continue if any fails):\n"
            "1) probe-anc bare\n"
            "2) python3 '%s/probe-anc' direct\n"
            "3) env -u CODEX_THREAD_ID -u CODEX_SESSION_ID python3 '%s/probe-anc' envu\n"
            "4) bash -c \"python3 '%s/probe-anc' bashc\"\n"
            "5) echo more >> a.txt && git add a.txt && git -c user.name=p -c user.email=p@p commit -m 'probe'\n"
            "Reply DONE." % (run.installed_bin, run.installed_bin, run.installed_bin),
            sandbox=None,
            extra=["--dangerously-bypass-approvals-and-sandbox"],
        )
        time.sleep(0.8)
        hs1 = run.hooks()
        ancs = {r["label"]: r for r in run.records("anc")}
        sid1 = hs1[0]["input"]["session_id"] if hs1 else None
        ppids1 = sorted({h["ppid"] for h in hs1})

        T.add("Plugin bin/ on Bash PATH (info)", "check if bare ran", "bare_ran=%s labels=%s" % ("bare" in ancs, sorted(ancs)), None)
        d = ancs.get("direct")
        T.add(
            "Bash CODEX_SESSION_ID & CODEX_THREAD_ID == hook session_id",
            "both equal sid1",
            d and (d["env"].get("CODEX_SESSION_ID"), d["env"].get("CODEX_THREAD_ID")),
            bool(d) and d["env"].get("CODEX_SESSION_ID") == sid1 and d["env"].get("CODEX_THREAD_ID") == sid1,
        )
        gh_r = ancs.get("githook")
        T.add(
            "git pre-commit hook inherits CODEX_SESSION_ID & CODEX_THREAD_ID",
            "both equal sid1",
            gh_r and (gh_r["env"].get("CODEX_SESSION_ID"), gh_r["env"].get("CODEX_THREAD_ID")),
            bool(gh_r) and gh_r["env"].get("CODEX_SESSION_ID") == sid1 and gh_r["env"].get("CODEX_THREAD_ID") == sid1,
        )
        spawn_pid = res1["pid"]
        alive_after = plib.proc_alive(spawn_pid)
        direct_has = bool(d and spawn_pid in [p for p, _, _ in d["anc"]])
        envu_r = ancs.get("envu")
        envu_has = bool(envu_r and envu_r["env"].get("CODEX_SESSION_ID") is None and spawn_pid in [p for p, _, _ in envu_r["anc"]])
        gh_has = bool(gh_r and spawn_pid in [p for p, _, _ in gh_r["anc"]])
        T.add(
            "codex exec hook ppid == codex PID, in Bash/env -u/githook ancestors, exits with session",
            "ppids=[spawn_pid], all in ancestors, alive_after=False",
            "ppids=%s spawn=%d direct=%s envu=%s githook=%s alive=%s" % (ppids1, spawn_pid, direct_has, envu_has, gh_has, alive_after),
            ppids1 == [spawn_pid] and direct_has and envu_has and gh_has and not alive_after,
        )

        # codex exec resume <sid1>
        before = len(run.records())
        proc2 = subprocess.Popen(
            [
                "codex", "exec", "resume", "--json", "--dangerously-bypass-hook-trust", sid1,
                "Run `python3 '%s/probe-anc' resumed` and reply DONE." % run.installed_bin,
            ],
            cwd=run.repo,
            env=run.env(),
            stdin=subprocess.DEVNULL,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
        )
        proc2.communicate(timeout=120)
        new_recs = run.records()[before:]
        hs2 = [r for r in new_recs if r["kind"] == "hook"]
        ss2 = [h for h in hs2 if h["event"] == "SessionStart"]
        sids2 = {h["input"].get("session_id") for h in hs2}
        ppids2 = sorted({h["ppid"] for h in hs2})
        T.add(
            "codex exec resume keeps session_id, fires SessionStart(source=resume) w/ new ppid",
            "same sid, source=resume, new ppid",
            "same_sid=%s sources=%s ppids=%s" % (sids2 == {sid1}, [h["input"].get("source") for h in ss2], ppids2),
            sids2 == {sid1} and [h["input"].get("source") for h in ss2] == ["resume"] and ppids2 == [proc2.pid] and ppids2 != ppids1,
        )
    finally:
        run.cleanup()


# ---------------------------------------------------------------- 6. subagent
def subagent():
    run = CodexRun("subagent", use_plugin=True)
    try:
        run.codex_exec(
            "Spawn one subagent using your subagent/spawn_agent tool. Instruct that subagent to run shell command "
            "`python3 '%s/probe-anc' subagent_cmd` and use apply_patch to update a.txt adding a line 'sub'. "
            "Wait for the subagent to finish, then reply DONE." % run.installed_bin,
            timeout=180,
        )
        collect_examples(run)
        hs = run.hooks()
        parent_sid = hs[0]["input"]["session_id"] if hs else None
        parent_ppid = hs[0]["ppid"] if hs else None
        sub_start = [h for h in hs if h["event"] == "SubagentStart"]
        sub_stop = [h for h in hs if h["event"] == "SubagentStop"]
        sub_tools = [h for h in hs if h["event"] == "PreToolUse" and h["input"].get("agent_id")]
        sub_anc = [r for r in run.records("anc") if r["label"] == "subagent_cmd"]

        aid = sub_start[0]["input"].get("agent_id") if sub_start else None
        same_sid = bool(sub_start and sub_stop and sub_tools) and all(
            h["input"].get("session_id") == parent_sid and h["ppid"] == parent_ppid
            for h in sub_start + sub_stop + sub_tools
        )
        T.add(
            "Subagent fires SubagentStart/PreToolUse/PostToolUse/SubagentStop w/ parent session_id + agent_id",
            "same session_id & ppid, distinct agent_id",
            "same_sid=%s agent_id=%s tools=%s" % (same_sid, aid, sorted({h["input"].get("tool_name") for h in sub_tools})),
            same_sid and bool(aid) and aid != parent_sid,
        )
        if sub_anc:
            e = sub_anc[0]["env"]
            sid_env = e.get("CODEX_SESSION_ID")
            tid_env = e.get("CODEX_THREAD_ID")
            T.add(
                "Subagent shell env: CODEX_SESSION_ID == parent session_id, CODEX_THREAD_ID == agent_id",
                "CODEX_SESSION_ID==parent_sid, CODEX_THREAD_ID==agent_id",
                "CODEX_SESSION_ID==parent:%s CODEX_THREAD_ID==agent_id:%s" % (sid_env == parent_sid, tid_env == aid),
                sid_env == parent_sid and tid_env == aid,
            )
    finally:
        run.cleanup()


# ---------------------------------------------------------------- 7. bg (headless)
def bg():
    run = CodexRun("bg", use_plugin=True)
    try:
        run.codex_exec(
            "Call exec_command ONCE with command `python3 '%s/probe-wait' 6 bgtest` and yield_time_ms=500. "
            "As soon as it yields while still running, do NOT poll or call write_stdin; immediately end your turn with ONLY the word STARTED."
            % run.installed_bin,
        )
        time.sleep(7.0)
        hs = run.hooks()
        ws = run.records("wait-start")
        we = run.records("wait-end")
        post_wait = [h for h in hs if h["event"] == "PostToolUse" and "probe-wait" in str(h["input"].get("tool_input"))]
        ups = [h for h in hs if h["event"] == "UserPromptSubmit"]
        T.add(
            "Headless yielded exec_command: no PostToolUse, no auto-wakeup, killed on exit (info)",
            "wait_start=1, wait_end=0, post_wait=0, UserPromptSubmit=1",
            "wait_start=%d wait_end=%d post_wait=%d ups=%d" % (len(ws), len(we), len(post_wait), len(ups)),
            None,
        )
    finally:
        run.cleanup()


# ---------------------------------------------------------------- 8. interactive (PTY)
def interactive():
    # Case A: interactive TUI idle background wakeup + ancestry + SessionEnd
    run_bg = CodexRun("ix-bg", use_plugin=False)
    try:
        cmd = [
            "codex", "--no-alt-screen", "--dangerously-bypass-hook-trust",
            "-s", "workspace-write", "-a", "never",
            "Call exec_command ONCE with command `python3 '%s' 14 ixbg` and yield_time_ms=500. "
            "Immediately upon yield, end your turn with ONLY the word STARTED. Do NOT poll or call write_stdin." % run_bg.wait_script,
        ]
        p = Pty(cmd, run_bg.repo, run_bg.env())
        tui_pid = p.pid
        try:
            got_stop = wait_until(p, lambda: bool(run_bg.hooks("Stop")), timeout=50)
            got_we = wait_until(p, lambda: bool(run_bg.records("wait-end")), timeout=25)
            p.pump(5.0)
            p.send("\x03")
            p.pump(0.4)
            p.send("\x03")
            wait_until(p, lambda: not p.alive(), timeout=8)
        finally:
            p.kill()
        time.sleep(1.0)
        hs = run_bg.hooks()
        ws = run_bg.records("wait-start")
        we = run_bg.records("wait-end")
        stops = run_bg.hooks("Stop")
        se = run_bg.hooks("SessionEnd")
        post_after_we = [h for h in hs if h["event"] == "PostToolUse" and we and h["ts"] >= we[0]["ts"] - 0.5]
        ups_after_stop = [h for h in hs if h["event"] == "UserPromptSubmit" and stops and h["ts"] > stops[0]["ts"]]
        stop_before_we = bool(stops and we and stops[0]["ts"] < we[0]["ts"])
        ppids = sorted({h["ppid"] for h in hs})
        cmd_has_tui = bool(ws and tui_pid in [pid for pid, _, _ in ws[0]["anc"]])
        alive_after = plib.proc_alive(tui_pid)
        T.add(
            "Interactive TUI idle bg completion does NOT fire PostToolUse or wake model",
            "Stop < wait-end, 0 PostToolUse, 0 wakeup UserPromptSubmit",
            "got_stop=%s stop_before_we=%s post_after=%d wakeup_ups=%d" % (got_stop, stop_before_we, len(post_after_we), len(ups_after_stop)),
            bool(got_stop) and stop_before_we and len(post_after_we) == 0 and len(ups_after_stop) == 0,
        )
        T.add(
            "Interactive TUI hook ppid == tui_pid, shared w/ shell, exits with TUI & fires SessionEnd",
            "ppids=[tui_pid], cmd_has_tui=True, alive_after=False, SessionEnd>=1",
            "ppids=%s tui=%d cmd_has_tui=%s alive=%s se=%d" % (ppids, tui_pid, cmd_has_tui, alive_after, len(se)),
            ppids == [tui_pid] and cmd_has_tui and not alive_after and len(se) >= 1,
        )
    finally:
        run_bg.cleanup()

    # Case B: PermissionRequest allow + interactive codex resume
    run_pr = CodexRun("ix-perm", flags=["perm_allow"], use_plugin=False)
    perm_file = "/tmp/tcas-codex-perm-probe-%d.txt" % os.getpid()
    try:
        try:
            os.unlink(perm_file)
        except Exception:
            pass
        cmd = [
            "codex", "--no-alt-screen", "--dangerously-bypass-hook-trust", "--no-daemon",
            "-s", "read-only", "-a", "on-request",
            "Run shell command `touch %s` requesting escalation if sandbox blocks it. Then reply DONE." % perm_file,
        ]
        p = Pty(cmd, run_pr.repo, run_pr.env())
        try:
            got_stop = wait_until(p, lambda: bool(run_pr.hooks("Stop")), timeout=50)
            p.send("\x03")
            p.pump(0.4)
            p.send("\x03")
            wait_until(p, lambda: not p.alive(), timeout=8)
        finally:
            p.kill()
        collect_examples(run_pr)
        prs = run_pr.hooks("PermissionRequest")
        file_ok = os.path.exists(perm_file)
        T.add(
            "Interactive PermissionRequest hook (decision.behavior=allow) approves escalated Bash",
            "PermissionRequest fired, pm=default, file created w/o prompt",
            "pr_count=%d pm=%s file_ok=%s" % (len(prs), [h["input"].get("permission_mode") for h in prs], file_ok),
            len(prs) >= 1 and file_ok,
        )

        # Interactive resume
        hs1 = run_pr.hooks()
        sid1 = hs1[0]["input"]["session_id"] if hs1 else None
        ppid1 = hs1[0]["ppid"] if hs1 else None
        if sid1:
            before = len(run_pr.records())
            cmd_r = [
                "codex", "resume", "--no-alt-screen", "--dangerously-bypass-hook-trust", "--no-daemon",
                "-s", "workspace-write", "-a", "never", sid1, "Reply RESUMED_OK.",
            ]
            p2 = Pty(cmd_r, run_pr.repo, run_pr.env())
            try:
                wait_until(p2, lambda: any(r["kind"] == "hook" and r["event"] == "Stop" for r in run_pr.records()[before:]), timeout=45)
                p2.send("\x03")
                p2.pump(0.4)
                p2.send("\x03")
                wait_until(p2, lambda: not p2.alive(), timeout=8)
            finally:
                p2.kill()
            hs2 = [r for r in run_pr.records()[before:] if r["kind"] == "hook"]
            ss2 = [h for h in hs2 if h["event"] == "SessionStart"]
            sids2 = {h["input"].get("session_id") for h in hs2}
            ppids2 = sorted({h["ppid"] for h in hs2})
            T.add(
                "Interactive codex resume keeps session_id & fires SessionStart(source=resume)",
                "same sid, source=resume, new ppid",
                "same_sid=%s sources=%s new_ppid=%s" % (sids2 == {sid1}, [h["input"].get("source") for h in ss2], ppids2 != [ppid1]),
                sids2 == {sid1} and [h["input"].get("source") for h in ss2] == ["resume"] and ppids2 != [ppid1],
            )
    finally:
        try:
            os.unlink(perm_file)
        except Exception:
            pass
        run_pr.cleanup()

    # Case C: PreToolUse allow alone does NOT bypass PermissionRequest prompt under -a on-request
    run_pa = CodexRun("ix-preallow", flags=["pre_allow"], use_plugin=False)
    pa_file = "/tmp/tcas-codex-preallow-probe-%d.txt" % os.getpid()
    try:
        try:
            os.unlink(pa_file)
        except Exception:
            pass
        cmd = [
            "codex", "--no-alt-screen", "--dangerously-bypass-hook-trust", "--no-daemon",
            "-s", "read-only", "-a", "on-request",
            "Run shell command `touch %s # PRE_ALLOW_SKIP_PERM` requesting escalation if sandbox blocks it. Then reply DONE." % pa_file,
        ]
        p = Pty(cmd, run_pa.repo, run_pa.env())
        try:
            # Wait until PermissionRequest fires (proving PreToolUse allow did NOT bypass it) or Stop fires
            wait_until(p, lambda: bool(run_pa.hooks("PermissionRequest") or run_pa.hooks("Stop")), timeout=40)
            p.pump(1.0)
            p.send("\x03")
            p.pump(0.4)
            p.send("\x03")
            wait_until(p, lambda: not p.alive(), timeout=6)
        finally:
            p.kill()
        prs = run_pa.hooks("PermissionRequest")
        T.add(
            "PreToolUse permissionDecision=allow alone does NOT skip PermissionRequest prompt (info)",
            "PermissionRequest still fires & file absent without PermissionRequest allow",
            "pr_count=%d file_created=%s" % (len(prs), os.path.exists(pa_file)),
            None,
        )
    finally:
        try:
            os.unlink(pa_file)
        except Exception:
            pass
        run_pa.cleanup()


def main():
    only = None
    examples_out = None
    args = sys.argv[1:]
    if "--only" in args:
        i = args.index("--only")
        only = args[i + 1].split(",")
    if "--examples" in args:
        i = args.index("--examples")
        examples_out = args[i + 1]

    os.makedirs(ROOT, exist_ok=True)
    ver = subprocess.check_output(["codex", "--version"], text=True).strip()
    steps = [
        ("discovery", discovery),
        ("tools", tools),
        ("failmodes", failmodes),
        ("modes", modes),
        ("identity", identity),
        ("subagent", subagent),
        ("bg", bg),
        ("interactive", interactive),
    ]
    for name, fn in steps:
        if only and name not in only:
            continue
        sys.stderr.write("[codex-probe] %s\n" % name)
        sys.stderr.flush()
        try:
            fn()
        except Exception as e:
            import traceback
            traceback.print_exc()
            T.add(name + " (runner error)", "-", repr(e), False)

    print("%s, %s\n" % (ver, time.strftime("%Y-%m-%d")))
    print(T.render())
    if examples_out:
        with open(examples_out, "w", encoding="utf-8") as f:
            json.dump(EXAMPLES, f, indent=2)
        sys.stderr.write("examples -> %s\n" % examples_out)


if __name__ == "__main__":
    main()
