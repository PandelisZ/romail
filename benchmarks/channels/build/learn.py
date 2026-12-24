"""What the app has learned in the habits test: data/habits_learned.json.
GPT-6 Luna sorts the tuning mail knowing only the channels' names. The first 120 mails it gets wrong are the ones the reader
"moved". RumoMail's own code (examples/channel_eval) has Luna write a note per channel from them, and drops a note that would
take mail the reader left alone, as the app does."""
import json,os,sys,subprocess,collections,random
os.chdir(os.path.join(os.path.dirname(os.path.abspath(__file__)),'..')); sys.path.insert(0,'.')
import bench
from concurrent.futures import ThreadPoolExecutor
BIN=os.environ['CHANNEL_EVAL'] # cargo build --release -p rumomail-ai --example channel_eval; LUNA='openai/gpt-6-luna'
T=bench.Test('habits'); gold=T.gold; T.notes,T.filed={},[]
pool=[m for m in bench.read('data/mail.jsonl') if m['split']=='tune' and m['id'] in gold]; random.Random(4).shuffle(pool)
def sort(ms):
    out={}
    with ThreadPoolExecutor(4) as p:
        for r in p.map(lambda b:bench.ask(LUNA,T,b),[ms[i:i+10] for i in range(0,len(ms),10)]): out.update(r['answers'])
    return out
got=sort(pool); ok=lambda i,y:y==gold[i]['channel'] or y in gold[i]['also']
wrong=[m for m in pool if not ok(m['id'],got[m['id']])]; moved=wrong[:120]; alone=[m for m in pool if m not in moved][:25]
print('knows only names:',1-len(wrong)/len(pool),'moved',len(moved),collections.Counter(gold[m['id']]['channel'] for m in moved))
ch=[dict(name=c['name'],description=c['description']) for c in T.channels]
filed=[dict(channel=gold[m['id']]['channel'],mail={k:m[k] for k in('id','from_name','from_email','subject','text','mailing_list')}) for m in moved]
r=json.loads(subprocess.run([BIN],input=json.dumps(dict(model='roder/codex/gpt-6-luna',reasoning='none',notes=True,channels=ch,filed=filed,mail=[],examples=25)),text=True,capture_output=True).stdout)
if not r['answer']: sys.exit(r['calls'])
notes=json.loads(r['answer'][r['answer'].index('{'):r['answer'].rindex('}')+1]); used={f['channel'] for f in filed}; notes={k:v for k,v in notes.items() if k in used}
T.notes=notes; again=sort(alone); took=collections.Counter(y for m in alone if (y:=again[m['id']]) and not ok(m['id'],y)); print('took from mail left alone',dict(took))
for c in T.channels:
    if took[c['name']]>max(1,len(alone)//4): notes.pop(c['name'],None)
    if not c['description'] and c['name'] in used: notes.setdefault(c['name'],'Only mail from the senders already put here, nothing else.')
json.dump(dict(notes=notes,filed=[dict(channel=f['channel'],**{k:f['mail'][k] for k in('id','from_name','from_email','subject','mailing_list')}) for f in filed]),open('data/habits_learned.json','w'),indent=1,ensure_ascii=False)
print(json.dumps(notes,indent=1,ensure_ascii=False))
