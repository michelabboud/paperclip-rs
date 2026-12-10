import base64, hashlib, hmac, json, os, socket, subprocess, sys, tempfile, time, urllib.request, urllib.error

OPENER = urllib.request.build_opener(urllib.request.ProxyHandler({}))
PORT = 20000
RESULTS = []

def call(method, path, body=None, cookie=None, bearer=None, extra=None, raw=None):
    data = raw if raw is not None else (json.dumps(body).encode() if body is not None else None)
    headers = {"Content-Type": "application/json", "Host": f"127.0.0.1:{PORT}", "Origin": f"http://127.0.0.1:{PORT}"}
    if cookie: headers["Cookie"] = cookie
    if bearer: headers["Authorization"] = f"Bearer {bearer}"
    if extra: headers.update(extra)
    req = urllib.request.Request(f"http://127.0.0.1:{PORT}{path}", data=data, method=method, headers=headers)
    try:
        with OPENER.open(req, timeout=15) as r:
            b = r.read()
            return r.status, (json.loads(b) if b else {}), r.headers.get("Set-Cookie")
    except urllib.error.HTTPError as e:
        b = e.read()
        try: parsed = json.loads(b) if b else {}
        except Exception: parsed = {"raw": b.decode(errors="replace")}
        return e.code, parsed, e.headers.get("Set-Cookie")

def scenario(name, fn):
    try:
        fn()
        RESULTS.append((name, "PASS", ""))
        print(f"{name} PASS")
    except Exception as ex:
        RESULTS.append((name, "FAIL", repr(ex)))
        print(f"{name} FAIL: {ex!r}")

def wait_run(rid, cookie, timeout=40):
    for _ in range(timeout * 2):
        st, r, _ = call("GET", f"/api/heartbeat-runs/{rid}", cookie=cookie)
        if st == 200 and r.get("status") in ("succeeded", "failed", "cancelled", "timed_out"):
            return r.get("status"), r
        time.sleep(0.5)
    return None, {}

def wake_capture(aid, issue_id, token_file, cookie):
    open(token_file, "w").close()  # truncate stale token so we wait for THIS run's write
    st, run, _ = call("POST", f"/api/agents/{aid}/wakeup", {"issueId": issue_id}, cookie=cookie)
    assert st == 202, (st, run)
    rid = run["id"]
    deadline = time.time() + 25
    while time.time() < deadline:
        if os.path.exists(token_file):
            lines = [x.strip() for x in open(token_file).read().splitlines() if x.strip()]
            if len(lines) >= 2: return lines[1], lines[0]
            if lines: return rid, lines[0]
        time.sleep(0.3)
    raise AssertionError("no run token captured")

def jwt_run_id(tok):
    try:
        part = tok.split(".")[1]
        return json.loads(base64.urlsafe_b64decode(part + "=" * (-len(part) % 4))).get("run_id")
    except Exception:
        return None

def wait_timer_capture(issue_id, token_file, cookie, timeout=150):
    """TS-native token: wait for assignment/timer dispatch; return only when
    the captured JWT run_id equals the issue checkoutRunId."""
    open(token_file, "w").close()
    deadline = time.time() + timeout
    while time.time() < deadline:
        if os.path.exists(token_file):
            lines = [x.strip() for x in open(token_file).read().splitlines() if x.strip()]
            if len(lines) >= 2:
                jr = jwt_run_id(lines[0])
                st, iss, _ = call("GET", f"/api/issues/{issue_id}", cookie=cookie)
                if jr and iss.get("checkoutRunId") == jr:
                    return jr, lines[0]
        time.sleep(0.5)
    raise AssertionError("no timer-dispatch token bound to issue checkout")


home = tempfile.mkdtemp(prefix="pc-scenarios-")
tok_a = os.path.join(home, "tokA.txt"); tok_b = os.path.join(home, "tokB.txt")
env = {**os.environ, "PORT": str(PORT), "HOST": "127.0.0.1", "PAPERCLIP_HOME": home,
       "PAPERCLIP_DEPLOYMENT_MODE": "authenticated",
       "PAPERCLIP_SIGNING_SECRET": "scenario-signing-secret-0123456789ab",
       "PAPERCLIP_SECRETS_MASTER_KEY": "00112233445566778899aabbccddeeff00112233445566778899aabbccddeeff",
       "RUST_LOG": "warn", "CARGO_HOME": "/tmp/pl-cargo-home"}
srv = None  # TS variant: server already running externally on 20000
state = {}
try:
    deadline = time.time() + 30
    while True:
        try:
            st, _, _ = call("GET", "/api/liveness")
            if st == 200: break
        except Exception: pass
        if time.time() > deadline: raise SystemExit("server did not start; see " + home + ".log")
        time.sleep(0.3)

    st, body, set_cookie = call("POST", "/api/auth/sign-up/email",
        {"name": "Scen Board", "email": "board@scen.test", "password": "correct horse battery staple"})
    assert st in (200, 201), (st, body)
    cookie = set_cookie.split(";")[0]
    st, claim, _ = call("POST", "/api/bootstrap/claim", {}, cookie=cookie)
    assert st == 200, (st, claim)
    state["cookie"] = cookie

    def s1():
        st, health, _ = call("GET", "/api/health")
        assert st == 200 and health.get("status") == "ok", (st, health)
        st, sess, _ = call("GET", "/api/auth/get-session", cookie=cookie)
        assert st == 200, (st, sess)
        user = sess.get("user") or sess
        assert user.get("email") == "board@scen.test", sess
    scenario("S1 health+session", s1)

    st, compA, _ = call("POST", "/api/companies", {"name": "ScenCo"}, cookie=cookie); assert st == 201, (st, compA)
    st, compB, _ = call("POST", "/api/companies", {"name": "OtherCo"}, cookie=cookie); assert st == 201, (st, compB)
    cidA, cidB = compA["id"], compB["id"]
    state.update(cidA=cidA, cidB=cidB)

    def mk_agent(name, cfg):
        st, a, _ = call("POST", f"/api/companies/{cidA}/agents",
                        {"name": name, "role": "engineer", "adapterType": "process", "adapterConfig": cfg}, cookie=cookie)
        assert st == 201, (st, a)
        return a["id"]
    aid_printf = mk_agent("Printf", {"command": "printf", "args": ["hello-scenarios"]})
    aid_a = mk_agent("AgentA", {"command": "sh", "args": ["-c", f"printf '%s\\n%s\\n' \"${{PAPERCLIP_API_KEY:-$PAPERCLIP_RUN_TOKEN}}\" $PAPERCLIP_RUN_ID > {tok_a}; sleep 10"]})
    aid_b = mk_agent("AgentB", {"command": "sh", "args": ["-c", f"printf '%s\\n%s\\n' \"${{PAPERCLIP_API_KEY:-$PAPERCLIP_RUN_TOKEN}}\" $PAPERCLIP_RUN_ID > {tok_b}; sleep 10"]})
    state.update(aid_printf=aid_printf, aid_a=aid_a, aid_b=aid_b)

    def mk_issue(cid, title, assignee):
        st, i, _ = call("POST", f"/api/companies/{cid}/issues", {"title": title, "assigneeAgentId": assignee}, cookie=cookie)
        assert st == 201, (st, i)
        return i
    issue1 = mk_issue(cidA, "Scenario task one", aid_a)
    issue2 = mk_issue(cidA, "Scenario task two", aid_b)
    state.update(issue1=issue1, issue2=issue2)

    def s2():
        assert compA["id"] != compB["id"]
        assert issue1["identifier"].endswith("-1"), issue1
        st, lstB, _ = call("GET", f"/api/companies/{cidB}/issues", cookie=cookie)
        assert st == 200 and all(i["id"] != issue1["id"] for i in lstB), (st, lstB)
        st, unk, _ = call("GET", "/api/companies/00000000-0000-0000-0000-000000000000/issues", cookie=cookie)
        assert st == 403, (st, unk)  # TS: admin still needs access to the (nonexistent) company
    scenario("S2 company isolation", s2)

    def s3():
        st, sec, _ = call("POST", f"/api/companies/{cidA}/secrets", {"name": "SCEN_KEY", "value": "scen-secret-9"}, cookie=cookie)
        assert st == 201 and "scen-secret-9" not in json.dumps(sec), (st, sec)
        state["secret_id"] = sec["id"]
        st, lst, _ = call("GET", f"/api/companies/{cidA}/secrets", cookie=cookie)
        assert st == 200 and "scen-secret-9" not in json.dumps(lst), (st, lst)
        st, bad, _ = call("POST", f"/api/companies/{cidA}/agents",
            {"name": "BadCfg", "role": "engineer", "adapterType": "process",
             "adapterConfig": {"command": "printf", "env": {"API_KEY": "leaked-value"}}}, cookie=cookie)
        assert st in (400, 422), (st, bad)
        assert "leaked-value" not in json.dumps(bad), bad
    scenario("S3 secret hygiene + credential-config reject", s3)

    def s4():
        st, c, _ = call("POST", f"/api/issues/{issue1['id']}/comments",
                        {"body": f"blocked by {issue2['identifier']} until done"}, cookie=cookie)
        assert st in (200, 201), (st, c)
        st, rel, _ = call("GET", f"/api/issues/{issue2['id']}", cookie=cookie)
        rw = rel.get("relatedWork") or {}
        assert st == 200 and issue1["id"] in json.dumps(rw.get("inbound", [])), (st, str(rw)[:300])
        st, doc, _ = call("PUT", f"/api/issues/{issue1['id']}/documents/plan",
                          {"format": "markdown", "body": "alpha beta gamma delta"}, cookie=cookie)
        assert st == 201, (st, doc)
        rev = doc["latestRevisionId"]
        gamma = {"quote": {"exact": "gamma", "prefix": "alpha beta ", "suffix": " delta"},
                 "position": {"normalizedStart": 11, "normalizedEnd": 16, "markdownStart": 11, "markdownEnd": 16}}
        st, th, _ = call("POST", f"/api/issues/{issue1['id']}/documents/plan/annotations",
                         {"baseRevisionId": rev, "baseRevisionNumber": 1, "selector": gamma, "body": "please check this"}, cookie=cookie)
        assert st == 201, (st, th)
        state["doc_rev"] = rev
    scenario("S4 comment+reference sync+document+annotation", s4)

    def s5():
        i3 = mk_issue(cidA, "Printf task", aid_printf)
        st, run, _ = call("POST", f"/api/agents/{aid_printf}/wakeup", {"issueId": i3["id"]}, cookie=cookie)
        assert st == 202, (st, run)
        status, runrow = wait_run(run["id"], cookie)
        assert status == "succeeded", status
        exec_id = (runrow or {}).get("id") or run["id"]
        st, ev, _ = call("GET", f"/api/heartbeat-runs/{exec_id}/events", cookie=cookie)
        assert st == 200 and "hello-scenarios" in json.dumps(ev), (st, ev)
        st, iss, _ = call("GET", f"/api/issues/{i3['id']}", cookie=cookie)
        assert iss.get("checkoutRunId") and iss.get("checkoutRunId") == iss.get("executionRunId"), (iss.get("checkoutRunId"), iss.get("executionRunId"), exec_id)
        st, summ, _ = call("GET", f"/api/companies/{cidA}/costs/summary", cookie=cookie)
        assert st == 200 and summ.get("companyId") == cidA, (st, summ)
    scenario("S5 wake fake process run + locks + costs", s5)

    def s6():
        rid, tok = wake_capture(aid_a, issue1["id"], tok_a, cookie)
        state["rid_a1"] = rid
        st, ctx, _ = call("GET", f"/api/issues/{issue1['id']}/heartbeat-context", bearer=tok)
        assert st == 200 and issue1["id"] in json.dumps(ctx), (st, str(ctx)[:400])
        bad = tok[:-3] + ("AAA" if not tok.endswith("AAA") else "BBB")
        st, _, _ = call("GET", f"/api/companies/{cidA}/issues", bearer=bad)
        assert st in (401, 403), st
        st, _, _ = call("GET", f"/api/companies/{cidA}/issues", bearer=tok,
                        extra={"X-Paperclip-Run-Id": "00000000-0000-0000-0000-000000000000"})
        assert st == 422, st
        # MCP stdio tools/list over the live server
        env2 = {**os.environ, "PAPERCLIP_API_KEY": tok, "PAPERCLIP_API_URL": f"http://127.0.0.1:{PORT}",
                "PAPERCLIP_RUN_ID": rid}
        p = subprocess.Popen(["/home/michel/projects/paperclip/server/node_modules/.bin/tsx", "/home/michel/projects/paperclip/packages/mcp-server/src/stdio.ts"],
                             stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True, env=env2)
        try:
            p.stdin.write(json.dumps({"jsonrpc": "2.0", "id": 1, "method": "initialize",
                "params": {"protocolVersion": "2024-11-05", "capabilities": {}, "clientInfo": {"name": "scen", "version": "1"}}}) + "\n")
            p.stdin.write(json.dumps({"jsonrpc": "2.0", "method": "notifications/initialized"}) + "\n")
            p.stdin.write(json.dumps({"jsonrpc": "2.0", "id": 2, "method": "tools/list", "params": {}}) + "\n")
            p.stdin.flush()
            tools = None; buf = ""
            deadline = time.time() + 20
            while time.time() < deadline:
                line = p.stdout.readline()
                if not line: break
                msg = json.loads(line)
                if msg.get("id") == 2:
                    tools = msg.get("result", {}).get("tools", [])
                    break
            assert tools is not None and len(tools) == 44, f"tools={None if tools is None else len(tools)}"
        finally:
            p.terminate()
            try: p.wait(timeout=5)
            except Exception: p.kill()
        wait_run(rid, cookie)
    scenario("S6 run-token auth + heartbeat-context + MCP 44 tools", s6)

    def s7():
        a7 = mk_agent("InteractA", {"command": "sh", "args": ["-c", f"printf '%s\\n%s\\n' \"${{PAPERCLIP_API_KEY:-$PAPERCLIP_RUN_TOKEN}}\" $PAPERCLIP_RUN_ID > {tok_a}; sleep 10"]})
        issue7 = mk_issue(cidA, "Interaction task", a7)
        rid, tok = wait_timer_capture(issue7["id"], tok_a, cookie)
        st, inter, _ = call("POST", f"/api/issues/{issue7['id']}/interactions",
            {"kind": "request_confirmation", "title": "Confirm deploy", "continuationPolicy": "wake_assignee",
             "payload": {"version": 1, "prompt": "Ship it?"}, "sourceRunId": rid}, bearer=tok)
        assert st == 201, (st, inter)
        iid = inter["id"]
        before = f"{tok}\n{rid}"
        wait_run(rid, cookie)
        st, acc, _ = call("POST", f"/api/issues/{issue7['id']}/interactions/{iid}/accept", {}, cookie=cookie)
        assert st == 200, (st, acc)
        assert acc.get("status") == "accepted", acc
        st, again, _ = call("POST", f"/api/issues/{issue7['id']}/interactions/{iid}/accept", {}, cookie=cookie)
        assert st == 409, (st, again)
        deadline = time.time() + 40
        woke = False
        while time.time() < deadline:
            cur = open(tok_a).read().strip()
            if cur and cur != before: woke = True; break
            time.sleep(0.4)
        assert woke, "no wake run token after accept"
        deadline = time.time() + 40
        while time.time() < deadline:
            st, iss, _ = call("GET", f"/api/issues/{issue7['id']}", cookie=cookie)
            erid = iss.get("executionRunId")
            if not erid: break
            st2, rr, _ = call("GET", f"/api/heartbeat-runs/{erid}", cookie=cookie)
            if rr.get("status") in ("succeeded", "failed", "cancelled", "timed_out"): break
            time.sleep(0.5)
    scenario("S7 interaction create(run-token)+accept+wake+replay 409", s7)

    PLACEHOLDER = "[Quarantined low-trust output omitted from higher-trust agent context. A trusted reviewer can inspect and promote a sanitized artifact.]"

    def s8():
        # TS low-trust execution prerequisites (genuine TS requirements, not porting artifacts):
        # isolated workspaces on, then a sandbox environment driver.
        st, exp, _ = call("PATCH", "/api/instance/settings/experimental",
            {"enableIsolatedWorkspaces": True, "enableIsolatedWorkspacesByDefault": True, "enableManagedSandboxOnly": True}, cookie=cookie)
        assert st == 200, (st, exp)
        a8 = mk_agent("TrustA", {"command": "sh", "args": ["-c", f"printf '%s\\n%s\\n' \"${{PAPERCLIP_API_KEY:-$PAPERCLIP_RUN_TOKEN}}\" $PAPERCLIP_RUN_ID > {tok_a}; sleep 10"]})
        b8 = mk_agent("TrustB", {"command": "sh", "args": ["-c", f"printf '%s\\n%s\\n' \"${{PAPERCLIP_API_KEY:-$PAPERCLIP_RUN_TOKEN}}\" $PAPERCLIP_RUN_ID > {tok_b}; sleep 10"]})
        issue8 = mk_issue(cidA, "Trust task", a8)
        policy = {"authorizationPolicy": {"trustPreset": "low_trust_review",
            "trustBoundary": {"mode": "low_trust_review", "companyId": cidA, "rootIssueId": issue8["id"]}}}
        st, patched, _ = call("PATCH", f"/api/issues/{issue8['id']}", {"executionPolicy": policy}, cookie=cookie)
        assert st == 200, (st, patched)
        rid, tok = wait_timer_capture(issue8["id"], tok_a, cookie)
        st, doc, _ = call("PUT", f"/api/issues/{issue8['id']}/documents/quarantine-plan",
                          {"format": "markdown", "body": "quarantined draft body"}, bearer=tok)
        assert st == 201, (st, doc)
        wait_run(rid, cookie)
        st, raw, _ = call("GET", f"/api/issues/{issue8['id']}/documents/quarantine-plan", cookie=cookie)
        assert (raw.get("sourceTrust") or {}).get("disposition") == "quarantined", raw.get("sourceTrust")
        assert st == 200 and "quarantined draft body" in json.dumps(raw), (st, str(raw)[:300])
        issue9 = mk_issue(cidA, "Trust reader task", b8)
        ridb, tokb = wait_timer_capture(issue9["id"], tok_b, cookie)
        st, rawb, _ = call("GET", f"/api/issues/{issue8['id']}/documents/quarantine-plan", bearer=tokb)
        assert st == 200 and "quarantined draft body" in json.dumps(rawb), (st, str(rawb)[:300])
        wait_run(ridb, cookie)
        st, cleared, _ = call("PATCH", f"/api/issues/{issue8['id']}", {"executionPolicy": None}, cookie=cookie)
        assert st == 200, (st, cleared)
        issue10 = mk_issue(cidA, "Trust reader two", b8)
        ridb2, tokb2 = wait_timer_capture(issue10["id"], tok_b, cookie)
        st, red, _ = call("GET", f"/api/issues/{issue8['id']}/documents/quarantine-plan", bearer=tokb2)
        assert st == 200, (st, red)
        assert red.get("body") == PLACEHOLDER and red.get("title") is None, str(red)[:400]
        wait_run(ridb2, cookie)
        st, raw2, _ = call("GET", f"/api/issues/{issue8['id']}/documents/quarantine-plan", cookie=cookie)
        assert st == 200 and "quarantined draft body" in json.dumps(raw2), (st, str(raw2)[:300])
    scenario("S8 sourceTrust quarantine stamping + reader redaction", s8)

    def s9():
        a9 = mk_agent("DecisionA", {"command": "sh", "args": ["-c", f"printf '%s\\n%s\\n' \"${{PAPERCLIP_API_KEY:-$PAPERCLIP_RUN_TOKEN}}\" $PAPERCLIP_RUN_ID > {tok_a}; sleep 10"]})
        issue4 = mk_issue(cidA, "Decision task", a9)
        rid, tok = wait_timer_capture(issue4["id"], tok_a, cookie, timeout=300)
        payload = {"title": "Ship it?", "body": "Ready to ship.", "options": [
            {"id": "go", "label": "Go", "effects": [{"type": "comment_on_issue", "targetIssueId": issue4["id"], "staleness": "strict", "bodyMarkdown": "Proceeding."}]},
            {"id": "wait", "label": "Wait", "effects": []}]}
        st, dec, _ = call("POST", f"/api/companies/{cidA}/decisions", payload, bearer=tok)
        assert st == 201, (st, dec)
        did = dec["id"]
        st, nope, _ = call("POST", f"/api/decisions/{did}/decide", {"optionId": "nope"}, cookie=cookie)
        assert st == 422, (st, nope)
        st, decided, _ = call("POST", f"/api/decisions/{did}/decide", {"optionId": "go"}, cookie=cookie)
        assert st == 200, (st, decided)
        st, fetched, _ = call("GET", f"/api/decisions/{did}", cookie=cookie)
        assert st == 200, (st, fetched)
        ex = fetched.get("executions") or []
        assert fetched.get("executionStatus") == "succeeded" and ex and ex[0].get("status") in ("executed", "succeeded"), fetched
        st, comments, _ = call("GET", f"/api/issues/{issue4['id']}/comments", cookie=cookie)
        assert st == 200 and "Proceeding." in json.dumps(comments), (st, str(comments)[:300])
        wait_run(rid, cookie)
    scenario("S9 decision create(run-token)+decide+effect executes", s9)

    def s10():
        st, routine, _ = call("POST", f"/api/companies/{cidA}/routines",
            {"title": "Webhook scen", "assigneeAgentId": aid_printf, "priority": "high"}, cookie=cookie)
        assert st == 201, (st, routine)
        rid_r = routine["id"]
        st, trig, _ = call("POST", f"/api/routines/{rid_r}/triggers",
            {"kind": "webhook"}, cookie=cookie)
        assert st == 201, (st, trig)
        trow = trig.get("trigger", trig)
        public_id = trow["publicId"]
        secret_value = (trig.get("secretMaterial") or {}).get("webhookSecret")
        assert secret_value, trig
        fire = f"/api/routine-triggers/public/{public_id}/fire"
        raw = b'{"hello":"world"}'
        st, runs0, _ = call("GET", f"/api/routines/{rid_r}/runs", cookie=cookie)
        n0 = len(runs0) if isinstance(runs0, list) else 0
        st, bad, _ = call("POST", fire, raw=raw, extra={"Authorization": "Bearer wrong-secret-value"})
        assert st == 401, (st, bad)
        mode = trow.get("signingMode")
        if mode == "hmac_sha256":
            ts = str(int(time.time()))
            sig = hmac.new(secret_value.encode(), f"{ts}.".encode() + raw, hashlib.sha256).hexdigest()
            st, fired, _ = call("POST", fire, raw=raw, extra={"x-paperclip-timestamp": ts, "x-paperclip-signature": sig})
        else:
            st, fired, _ = call("POST", fire, raw=raw, extra={"Authorization": f"Bearer {secret_value}"})
        assert st == 202, (st, fired)
        st, runs1, _ = call("GET", f"/api/routines/{rid_r}/runs", cookie=cookie)
        assert st == 200 and isinstance(runs1, list) and len(runs1) == n0 + 1, (st, runs1)
        assert "webhook" in json.dumps(runs1[-1]), runs1[-1]
    scenario("S10 routine webhook HMAC fire (bad 401/good 202)", s10)

finally:
    pass  # external TS server stays up for inspection

print("---SUMMARY---")
fails = 0
for name, res, why in RESULTS:
    print(f"{name}: {res}" + (f" ({why})" if why else ""))
    if res != "PASS": fails += 1
print(f"TOTAL {len(RESULTS) - fails}/{len(RESULTS)} PASS")
sys.exit(1 if fails else 0)
