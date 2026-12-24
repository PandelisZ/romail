"""The Hugging Face dataset folder (hf/): one table per test with the mail and its right answer together."""
import json,os,shutil
os.chdir(os.path.join(os.path.dirname(os.path.abspath(__file__)),'..')); R=lambda p:[json.loads(l) for l in open(p)]
shutil.rmtree('hf',ignore_errors=True); mail={m['id']:m for m in R('data/mail.jsonl')}; n={}
for t in('four_channels','custom_channels','habits'):
    os.makedirs('hf/'+t)
    for s in('tune','test'):
        rows=[dict({k:v for k,v in mail[g['id']].items() if k!='split'},channel=g['channel'],also_accepted=g['also']) for g in R(f'data/{t}.jsonl') if mail[g['id']]['split']==s]
        if rows: open(f'hf/{t}/{s}.jsonl','w').writelines(json.dumps(r,ensure_ascii=False)+'\n' for r in rows); n[t,s]=len(rows)
for f in('data/channels.json','data/habits_learned.json','scores.json'): shutil.copy(f,'hf/')
shutil.copytree('results','hf/results')
configs=''.join(f'- config_name: {t}\n'+('  default: true\n' if t=='four_channels' else '')+'  data_files:\n'+''.join(f'  - split: {s}\n    path: {t}/{s}.jsonl\n' for s in('tune','test') if (t,s) in n) for t in('four_channels','custom_channels','habits'))
body=open('README.md').read()
open('hf/README.md','w').write(f'''---
license: cc-by-4.0
language: en
pretty_name: RumoMail Channels
task_categories: [text-classification]
tags: [email, synthetic, benchmark, decisions]
size_categories: [n<1K]
configs:
{configs}---

'''+body)
print(n)
