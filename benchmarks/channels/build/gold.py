"""labels-*.json to data/<test>.jsonl, for the mails that are still in data/mail.jsonl."""
import json,os,collections
os.chdir(os.path.dirname(os.path.abspath(__file__)))
mail=[json.loads(l) for l in open('../data/mail.jsonl')]
for f,t in(('four','four_channels'),('custom','custom_channels'),('habits','habits')):
    g=json.load(open(f'labels-{f}.json')); rows=[dict(id=m['id'],channel=g[m['id']]['channel'],also=g[m['id']]['also']) for m in mail if m['id'] in g]
    open(f'../data/{t}.jsonl','w').writelines(json.dumps(r)+'\n' for r in rows)
    print(t,len(rows),dict(collections.Counter(r['channel'] for r in rows)),'two right',sum(bool(r['also']) for r in rows),'missing',[m['id'] for m in mail if m['id'] not in g and (m['split']=='test' or f!='custom')][:5])
if os.path.exists('labels-again.json'):
    a,g=json.load(open('labels-again.json')),json.load(open('labels-four.json')); n=len(a)
    print('again: same',sum(a[i]['channel']==g[i]['channel'] for i in a),'of',n,'; same or both accepted',sum(a[i]['channel']==g[i]['channel'] or a[i]['channel'] in g[i]['also'] or g[i]['channel'] in a[i]['also'] for i in a))
