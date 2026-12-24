"""Write the benchmark's mail with Claude Haiku from the generic descriptions below. No real mail is used anywhere.
Each call invents four senders, who write five mails each. Resumes. usage: write.py [--senders 200]"""
import json,random,os,re,hashlib,argparse,threading
from concurrent.futures import ThreadPoolExecutor
from ai import ask
a=argparse.ArgumentParser(); a.add_argument('--senders',type=int,default=212); a.add_argument('--at-once',type=int,default=9); o=a.parse_args()
os.chdir(os.path.dirname(os.path.abspath(__file__))); os.makedirs('parts',exist_ok=True)
# kind of sender: (weight, what it is, the mails it may send)
SENDERS={
'app':(26,'a software service the reader uses for work (say what sort: notes, forms, storage, accounting, design, support desk, analytics, HR, signatures, chat, video calls ...)',
 ['monthly product news with three new features','invoice or receipt for the plan','the trial ends in a few days','a payment failed and the card must be updated','new sign-in or changed security setting','terms or privacy policy change','prices or plan limits change next month','weekly summary of the reader\'s own numbers','usage is close to the limit','tips for getting more out of the product','a comment or direct message that a named colleague wrote, passed on by the app with its full text','digest: how many unread messages and tasks are waiting','a discount for upgrading to the yearly plan','answer of a named support agent to a question the reader asked','someone invited the reader to a workspace','an export or report the reader asked for is ready','a customer survey','planned maintenance']),
'shop':(16,'a shop (say which goods) that sells online',
 ['order confirmed','parcel sent, with tracking','parcel delivered','delivery delayed or missed','refund for a return','weekend sale','something from the wish list costs less now','please review what you bought','loyalty points expire soon','back in stock','a password was changed','gift guide with an article-like text','pre-order opens','the shop asks a question about one order, written by a named employee']),
'travel':(9,'an airline, railway, hotel, car rental, ride service or booking site',
 ['booking confirmed, with itinerary','online check-in is open','the departure time or gate changed','receipt for a ride or a stay','offers for spring','how was your trip, please rate','loyalty status and new benefits','cancellation and refund','a host or a hotel employee writes personally about the arrival']),
'money':(12,'a bank, card, payroll, insurance, accounting or payment company',
 ['monthly statement is ready','payment received','money sent','card declined','low balance','a new product for customers','invoice to pay for the premium','terms change','suspicious payment, please confirm','document needed to keep the account open','newsletter about the economy or about personal finance','tax form is ready']),
'events':(20,'an organiser of meetups, conferences, dinners, hackathons or classes, or the platform that sends mail for hosts',
 ['mass invitation to an event','call for speakers','registration confirmed, with ticket','you are on the waiting list','registration awaits the host\'s approval','starts tomorrow, with address and entry details','message from the host to all guests','the event was moved or cancelled','thanks for coming, slides and feedback form','list of events of the week','early-bird prices end soon','a receipt for a paid ticket','the organiser writes personally to ask the reader to join a panel']),
'media':(16,'an author, a magazine, a podcast or a company blog with an e-mail newsletter',
 ['a normal issue with an essay','a digest of links with short comments','an issue mostly for software developers','an interview','a sponsored issue','the paid subscription was renewed, receipt','please confirm how often you want mail, preferences changed','the author answers a reply the reader sent','special offer for the paid edition','the year in review']),
'person':(34,'a real person who knows the reader: colleague, customer, supplier, friend, relative, former classmate, neighbour, freelancer, landlord',
 ['a short question','answer in a running thread (subject starts with Re:)','asks for feedback on a draft or a plan','introduces two people to each other','suggests times for a call or a coffee','sends a freelance invoice with a personal note','says thanks after a meeting','shares a link and says why','forwards something with two lines of comment','changes private plans','reports a problem with the reader\'s product','a long update about work and life','invites the reader personally to dinner or a small party','asks to be paid back for something','a reply to a whole group','one or two lines only, typed on a phone']),
'outreach':(18,'someone the reader does not know who sells something, recruits, seeks a partnership or raises or invests money, mailing many people with a template',
 ['first cold pitch','follow-up "just bumping this" (subject starts with Re: though there was no earlier exchange)','third follow-up with a break-up line','offer of a free audit or pilot','recruiting mail for a job','agency offers candidates or developers','an investment firm mails many founders','offers to buy the company or its domain','invites to a webinar for buyers','asks for a guest post or a link','very personal in tone, mentions the reader\'s company, yet clearly a template']),
'investor':(10,'a venture investor, angel, accelerator, fund administrator or cap-table tool',
 ['a partner who met the reader writes a personal follow-up','asks for the monthly numbers','quarterly letter to everybody on the list','documents to sign for the round','cap table changed','invitation to a founders\' event of the fund','a rejection, written personally','newsletter about the market','a wire for the investment has arrived','a warm introduction to another investor']),
'dev':(22,'a platform for software developers (code hosting, builds, hosting, error tracking, databases, domains, packages, model APIs, monitoring)',
 ['a build failed','a deployment succeeded','new error in production','someone commented on a pull request, with the text','release notes and changelog','incident report','security advisory for a dependency','quota nearly used','invoice','spending limit reached','an API version is switched off next quarter','domain renews soon','weekly report of uptime or performance','developer newsletter','conference of the platform, early tickets','a key was created','invited to a repository']),
'public':(9,'a school, doctor, dentist, utility, city office, sports club, library or housing manager',
 ['appointment reminder','bill','letter to all parents or members','a named person there answers the reader','planned outage','membership renewed, receipt','newsletter','results or a document can be collected','course or class booked','change of opening hours']),
'calendar':(10,'a calendar or booking tool that writes for a named person',
 ['invitation to a meeting','meeting moved','meeting cancelled','new booking through the reader\'s booking page','reminder one hour before','somebody accepted or declined','the guest left a note with the booking','weekly agenda','news about the tool']),
}
PLACES='Lisbon,Leeds,Osaka,Nairobi,Toronto,Austin,Kraków,Melbourne,Bogotá,Malmö,Pune,Rotterdam,Cape Town,Denver,Lyon,Tallinn,Seoul,Porto Alegre,Dublin,Chicago'.split(',')
STYLES=['plain and short','chatty','formal','with a long legal footer and unsubscribe text','with a table flattened to lines of text','with many links between the lines','with tracking parameters in links and leftover button labels','slightly clumsy English','warm','terse, almost machine-like','with emoji','with a long quoted thread below','two short paragraphs','long, 250 to 450 words']
rng=random.Random(20261224); bag=[k for k,(w,_,_) in SENDERS.items() for _ in range(w)]
while len(bag)<o.senders: bag+=bag
rng.shuffle(bag); used={k:[] for k in SENDERS}; plan=[]
for k in bag[:o.senders]:
    kinds=[]
    while len(kinds)<5:
        if not used[k]: used[k]=rng.sample(SENDERS[k][2],len(SENDERS[k][2]))
        x=used[k].pop()
        if x not in kinds: kinds.append(x)
        elif len(SENDERS[k][2])<=5: break
    plan.append(dict(sender=SENDERS[k][1],type=k,place=rng.choice(PLACES),initial=rng.choice('ABCDEFGHIJKLMNOPRSTUVWYZ'),mails=[dict(about=x,style=rng.choice(STYLES)) for x in kinds]))
s=dict(type='string'); O=lambda **p:dict(type='object',required=list(p),additionalProperties=False,properties=p)
SCHEMA=O(senders=dict(type='array',items=O(n=dict(type='integer'),mails=dict(type='array',items=O(k=dict(type='integer'),from_name=s,from_email=s,subject=s,text=s,mailing_list=dict(type='boolean'))))))
SYS='''You write realistic invented e-mails for a public test of e-mail sorters. You get four descriptions of senders, each with five mails to write. For each sender invent one name (company or person, fitting its place; its name starts with the given initial) and write all its mails from it, complete, as they would really arrive.
- The reader is Alex Morgan, who runs a small software company, Northwind Labs. Automated mail often does not name the reader.
- Follow "about" and "style". Between 40 and 200 words unless the style says long; people often write less. Vary openings, layout and wording: no two mails may read alike. Real mail is untidy: leave in footers, addresses, button labels, "view in browser".
- Everything is invented: people, companies, products, streets, numbers. Never name a real company, product, brand, event, public person, or a card network; write "card ending 4821". Use uncommon invented company names, not real ones.
- Every address and link ends in .example (https://app.name.example/x). Phone numbers use 555-01xx.
- Dates lie between November 2026 and February 2027.
- mailing_list is true when the mail would carry an unsubscribe header (newsletters, promotions, most mass mail; seldom outreach; never people).
- Plain text as a mail program shows it, line breaks as \\n, no HTML, no placeholders in brackets. Never say which category a mail belongs in.'''
def part(i):
    p=f'parts/{i:03}.json'; b=plan[i*4:i*4+4]
    if os.path.exists(p): return
    r,_=ask('claude-haiku-5-5',SYS,json.dumps([dict(n=n,**{k:v for k,v in x.items() if k!='type'}) for n,x in enumerate(b)],ensure_ascii=False),SCHEMA)
    out=[dict({k:(v.strip() if isinstance(v,str) else v) for k,v in m.items() if k!='k'},kind=b[q['n']]['type'],about=b[q['n']]['mails'][m['k']]['about']) for q in r['senders'] if 0<=q['n']<len(b) for m in q['mails'] if 0<=m['k']<len(b[q['n']]['mails'])]
    json.dump(out,open(p,'w'),ensure_ascii=False,indent=1); print(i,len(out),flush=True)
def safe(i):
    try: part(i)
    except Exception as e: print(i,'failed',str(e)[:160],flush=True)
if __name__=='__main__':
    with ThreadPoolExecutor(o.at_once) as ex: list(ex.map(safe,range((len(plan)+3)//4)))
