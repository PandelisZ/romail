"""One question to a Claude model: no tools, no saved session, answer checked against a schema."""
import json,subprocess,tempfile,time
def ask(model,system,prompt,schema,tries=3,effort=None):
    cmd=['claude','-p','--model',model,'--tools','','--strict-mcp-config','--setting-sources','','--disable-slash-commands','--no-session-persistence','--output-format','json','--system-prompt',system,'--json-schema',json.dumps(schema)]
    if effort: cmd+=['--effort',effort]
    why=''
    for i in range(tries):
        with tempfile.TemporaryDirectory() as d:
            try: p=subprocess.run(cmd,input=prompt,text=True,capture_output=True,cwd=d,timeout=900)
            except subprocess.TimeoutExpired: why='timeout'; continue
        try:
            r=json.loads(p.stdout)
            if not r.get('is_error') and r.get('structured_output') is not None: return r['structured_output'],set(r.get('modelUsage') or {})
            why=str(r.get('subtype'))+' '+str(r.get('result'))[:160]
        except ValueError: why=(p.stderr or p.stdout)[:200]
        time.sleep(5*(i+1))
    raise RuntimeError(why)
