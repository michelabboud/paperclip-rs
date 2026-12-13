#!/usr/bin/env python3
"""List the HTTP routes of upstream Paperclip that this port does not serve.

Usage: python3 scripts/route_gap.py PATH_TO_UPSTREAM [--markdown]

The comparison reads source text. It ignores parameter names and finds only
routes declared with a literal path, so treat a single surprising line as a
question, not as proof.
"""
import collections
import glob
import os
import re
import sys

# Routers that upstream mounts below a prefix instead of directly at /api.
MOUNTS = {"routes/companies.ts": "/companies", "routes/auth.ts": "/auth", "routes/health.ts": "/health", "routes/ready.ts": "/ready",
          "routes/liveness.ts": "/liveness", "routes/cloud.ts": "/cloud",
          "routes/customer-success.ts": "/customer-success/v1"}

# Every upstream route file belongs to exactly one wave of the parity program.
WAVES = {
    "1 Everyday views and personal settings": """sidebar-preferences inbox-dismissals resource-memberships recent-tasks
        folders sidebar-badges announcements user-profiles dashboard activity agents companies projects routines health ready liveness
        issue-document-batch agent-avatars agent-profile-avatar auth link-previews board-chat agent-chat-messages""",
    "2 Core work": """issues assets file-resources execution-workspaces task-workspaces environments costs secrets
        access adapters instance-settings instance-database-backups instance-server-metrics cases case-handoffs
        decisions project-tools llms agent-commentary agent-observability""",
    "3 Tools and permissions": """tool-access tool-gateway plugins company-skills connection-intents mcp-skills mcp-apps
        public-mcp agent-permission-grants agent-project-access agent-interaction-permissions
        prompt-injection-prevention connection-event-wake plugin-ui-static""",
    "4 Automation and oversight": """status-cards summary-slots attention decision-queues decision-training
        decision-models responsibilities responsibility-automation responsibility-bars responsibility-dashboard
        responsibility-metrics responsibility-runs responsibility-status-reports responsibility-summaries workflows
        routine-suggestions inbox-agent-policy fast-responses built-in-agents primary-agent managed-agent-profiles
        remote-agent-profiles agent-setup-progress onboarding-chat onboarding-seed""",
    "5 Channels and outside services": """chat-channels slack-tools email voice-sessions browser-use ai-connections
        headless-queues-events headless-channels-schemas headless-identity""",
    "Proposed to leave out": """cloud cloud-inference smoke-lab customer-success onboarding-telemetry
        ephemeral-enrollment workload-identity tailscale-connections grok-bot""",
}
PARAM = re.compile(r"\{\*?[^}]*\}|:[A-Za-z_]+(?:\([^)]*\))?|\*[a-z]*")


def normalize(path):
    return PARAM.sub("{}", path).rstrip("/") or "/"


def upstream_routes(root):
    base = os.path.join(root, "server", "src")
    found = {}
    pattern = re.compile(r"\b\w*[rR]outer\w*\s*\.(get|post|put|patch|delete)\(\s*[\"'`]([^\"'`]+)[\"'`]")
    for name in glob.glob(base + "/**/*.ts", recursive=True):
        if ".test." in name or "/__tests__/" in name:
            continue
        text = open(name, errors="replace").read()
        rel = os.path.relpath(name, base)
        for match in pattern.finditer(text):
            path = MOUNTS.get(rel, "") + match[2]
            path = re.sub(r"^/api(?=/)", "", path)
            line = text.count("\n", 0, match.start()) + 1
            found.setdefault((match[1].upper(), normalize(path)), (rel, line, path.rstrip("/")))
    return found


def port_routes():
    here = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
    found = set()
    for name in glob.glob(here + "/crates/paperclip-server/src/**/*.rs", recursive=True):
        text = open(name).read()
        for match in re.finditer(r"\.route\(\s*(?:\"([^\"]+)\"|([A-Z_]+))\s*,", text):
            path = match[1]
            if not path:
                const = re.search(r"const " + match[2] + r"\s*:\s*&str\s*=\s*\"([^\"]+)\"", text)
                if not const:
                    continue
                path = const[1]
            end, depth = match.end(), 1
            while depth and end < len(text):
                depth += (text[end] == "(") - (text[end] == ")")
                end += 1
            for verb in re.findall(r"\b(get|post|put|patch|delete)\(", text[match.end() : end]):
                found.add((verb.upper(), normalize(re.sub(r"^/api(?=/)", "", path))))
    return found


def main():
    if len(sys.argv) < 2 or not os.path.isdir(os.path.join(sys.argv[1], "server", "src")):
        sys.exit(__doc__)
    wanted, served = upstream_routes(sys.argv[1]), port_routes()
    missing = collections.defaultdict(list)
    for key, (rel, line, path) in sorted(wanted.items()):
        if key not in served:
            missing[rel].append((key[0], path, line))
    wave_of = {f"routes/{stem}.ts": wave for wave, stems in WAVES.items() for stem in stems.split()}
    unknown = sorted(set(missing) - set(wave_of))
    if unknown:
        sys.exit("files without a wave: " + ", ".join(unknown))
    total = sum(map(len, missing.values()))
    markdown = "--markdown" in sys.argv
    print(f"Upstream routes: {len(wanted)}. Served here: {len(wanted) - total}. Missing: {total}.")
    for wave in WAVES:
        files = sorted((f for f in missing if wave_of[f] == wave), key=lambda f: -len(missing[f]))
        count = sum(len(missing[f]) for f in files)
        print(f"\n## {wave}: {count} routes\n" if markdown else f"{count:4} {wave}")
        if markdown:
            for rel in files:
                print(f"### {rel} ({len(missing[rel])})\n")
                for verb, path, line in missing[rel]:
                    print(f"- `{verb} {path}` (line {line})")
                print()


if __name__ == "__main__":
    main()
