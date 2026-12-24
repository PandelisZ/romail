"""README.md from its template and scores.json; and three sample mails for the website's benchmark.json (first argument)."""
import json,os,sys
os.chdir(os.path.join(os.path.dirname(os.path.abspath(__file__)),'..'))
A=[json.loads(l) for l in open('data/mail.jsonl')]; G={t:{g['id']:g for g in map(json.loads,open(f'data/{t}.jsonl'))} for t in('four_channels','custom_channels','habits')}
def pick(about):
    return min((m for m in A if m['split']=='test' and m['about'].startswith(about)),key=lambda m:(sum(bool(G[t][m['id']]['also']) for t in G),abs(len(m['text'])-330)))
p=sys.argv[1];d=json.load(open(p))
d['samples']=[dict(sender=m['from_name'],subject=m['subject'],text=' '.join(m['text'].split())[:230].rsplit(' ',1)[0]+'…',answers=[G[t][m['id']]['channel'] for t in G]) for m in map(pick,('follow-up "just','starts tomorrow','quarterly letter'))]
json.dump(d,open(p,'w'),indent=1,ensure_ascii=False)
for m in d['samples']: print(m)
S=json.load(open('scores.json')); by={}
for r in S: by.setdefault(r['model'],{})[r['test']]=r
N=json.load(open('models.json'))['models']; pc=lambda r:f"{r['accuracy']*100:.1f}%"
t='| Model | Overall | 95% interval | Four channels | Custom channels | Habits | $ per 1,000 mails | Seconds |\n|---|---|---|---|---|---|---|---|\n'
for m,b in sorted(by.items(),key=lambda x:-x[1]['overall']['accuracy']):
    o=b['overall']; t+=f"| {N[m][0]} ({N[m][1]}) | **{pc(o)}** | {o['low']*100:.1f} to {o['high']*100:.1f} | {pc(b['four_channels'])} | {pc(b['custom_channels'])} | {pc(b['habits'])} | {o['usd_per_1000']:.3f} | {o['seconds']:.2f} |\n"
s=open('build/README.tmpl').read()
for k,v in {'TABLE':t.strip(),'TEST':str(d['mails']),'SENDERS':str(d['senders']),'ALL':str(d['total']),'AGAIN':d['again']}.items(): s=s.replace(f'@@{k}@@',v)
assert '@@' not in s; open('README.md','w').write(s)
