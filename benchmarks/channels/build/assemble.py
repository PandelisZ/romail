"""parts/ to data/mail.jsonl: checks every mail, drops what fails, splits by a hash of the text (4 in 10 tune, 6 in 10 test)."""
import json,glob,hashlib,re,os,collections
os.chdir(os.path.dirname(os.path.abspath(__file__)))
BRANDS=re.compile(r'\b(google|gmail|linkedin|iphone|ipad|macbook|microsoft|amazon|aws|azure|github|gitlab|slack|stripe|paypal|uber|lyft|airbnb|facebook|instagram|twitter|openai|anthropic|claude|chatgpt|vercel|netlify|cloudflare|figma|luma|eventbrite|netflix|spotify|shopify|hubspot|salesforce|discord|telegram|whatsapp|youtube|tiktok|reddit|substack|y ?combinator|techcrunch|revolut|visa|mastercard|amex|american express|fedex|dhl|usps|docusign|calendly|dropbox|heroku|datadog|sentry|supabase|mongodb|nvidia|tesla|hugging ?face|product ?hunt|crunchbase|trustpilot|zoom (?:link|call|meeting)|google meet|ycombinator|sepa|swift)\b',re.I)
out,why,seen=[],collections.Counter(),set()
for p in sorted(glob.glob('parts/*.json')):
    for m in json.load(open(p)):
        t='\n'.join((m['from_name'],m['from_email'],m['subject'],m['text'])); bad=None
        if not m['text'] or not m['subject'] or not m['from_name']: bad='empty'
        elif not re.fullmatch(r'[^@\s]+@[\w.-]+\.example',m['from_email']): bad='address'
        elif [h for h in re.findall(r'(?:https?://|[\w.+-]+@)([\w.-]+\w)',t) if not h.endswith('.example')]: bad='link'
        elif b:=[x for x in BRANDS.findall(t) if x!='swift']: bad='brand '+b[0].lower()
        elif re.search(r'\[(link|name|number|address|date)\]',t,re.I): bad='placeholder'
        elif len(m['text'].split())<4: bad='short'
        k=re.sub(r'\W+',' ',m['text'].lower())[:160]
        if not bad and k in seen: bad='twice'
        if bad: why[bad]+=1; continue
        seen.add(k); id_=hashlib.sha256(t.encode()).hexdigest()[:10]
        out.append(dict(id=id_,split='tune' if int(id_[:6],16)%10<4 else 'test',**{f:m[f] for f in('from_name','from_email','subject','text','mailing_list')},sender_kind=m['kind'],about=m['about']))
out.sort(key=lambda m:m['id'])
with open('../data/mail.jsonl','w') as f: f.writelines(json.dumps(m,ensure_ascii=False)+'\n' for m in out)
w=sorted(len(m['text'].split()) for m in out)
print(len(out),'mails',collections.Counter(m['split'] for m in out),'senders',len({m['from_email'].split('@')[1].split('.')[-2] for m in out}),'words 10/50/90%',[w[int(len(w)*q)] for q in(.1,.5,.9)],w[-1],'dropped',dict(why)); print(collections.Counter(m['sender_kind'] for m in out))
