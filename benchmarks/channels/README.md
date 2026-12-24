# RumoMail Channels

How well does a model sort mail into the channels a person made? [RumoMail](https://rumomail.com) uses this test to choose
the model that files an Inbox. The results, with charts, are at **[rumomail.com/benchmark](https://rumomail.com/benchmark/)**.

| Model | Overall | 95% interval | Four channels | Custom channels | Habits | $ per 1,000 mails | Seconds |
|---|---|---|---|---|---|---|---|
| DeepSeek V4.1 Flash (DeepSeek) | **93.3%** | 92.0 to 94.6 | 95.3% | 95.2% | 89.5% | 0.055 | 0.64 |
| D1.3 Ultra (Liquid) | **92.7%** | 91.3 to 94.0 | 95.0% | 93.4% | 89.8% | 0.027 | 0.55 |
| Gemini Decision 2 (Google) | **92.1%** | 90.7 to 93.4 | 96.8% | 95.3% | 84.1% | 0.066 | 0.48 |
| GPT-6 Luna (OpenAI) | **92.0%** | 90.8 to 93.3 | 96.1% | 93.4% | 86.6% | 0.016 | 0.74 |
| Drex Max v2 (Nace AI) | **91.8%** | 90.5 to 93.1 | 97.8% | 94.3% | 83.3% | 0.039 | 0.87 |
| Jev 1.16 (TypeSafe) | **91.3%** | 89.8 to 92.6 | 95.3% | 94.1% | 84.4% | 0.031 | 0.38 |
| DeepSeek V4 Pro (DeepSeek) | **91.2%** | 89.6 to 92.6 | 95.9% | 92.2% | 85.5% | 0.143 | 0.81 |
| pplx-decider v1.2 (Perplexity) | **91.1%** | 89.7 to 92.5 | 97.1% | 93.9% | 82.3% | 0.013 | 0.67 |
| Decisions Fast (Parallel) | **91.0%** | 89.5 to 92.4 | 94.7% | 93.5% | 84.7% | 0.100 | 0.89 |
| SubQ Snap 1.3 (Subquadratic) | **89.9%** | 88.4 to 91.3 | 96.7% | 93.2% | 79.6% | 0.013 | 0.53 |
| Microsoft Decision 1.1 (Microsoft) | **89.5%** | 87.9 to 91.0 | 95.5% | 91.9% | 81.2% | 0.028 | 0.53 |
| D1.3 (Liquid) | **88.6%** | 86.8 to 90.3 | 94.8% | 88.2% | 82.8% | 0.013 | 0.66 |
| GPT-6 Luna Decisions (OpenAI) | **87.8%** | 86.1 to 89.4 | 93.0% | 90.7% | 79.6% | 0.069 | 0.49 |
| Claude Haiku 5.5 (Anthropic) | **87.8%** | 86.1 to 89.4 | 93.4% | 89.4% | 80.5% | 0.047 | 0.95 |
| Clef 2 (Cloudflare) | **87.2%** | 85.6 to 88.8 | 94.9% | 94.3% | 72.5% | 0.173 | 0.53 |
| Nemotron 3.5 Decision 8B (NVIDIA) | **85.5%** | 83.6 to 87.3 | 92.3% | 87.2% | 76.9% | 0.121 | 0.85 |
| Clef Flash (Cloudflare) | **83.9%** | 81.7 to 85.9 | 91.6% | 87.3% | 72.6% | 0.027 | 0.63 |

Accuracy is the mean of three rounds, with a 95% interval drawn over the mails. Where two intervals overlap widely, the order could change on other mail.
Cost is what the provider charged. Seconds are the median for one request of ten mails, from one computer on one day.

## The tests

All three use the same 558 mails of the `test` split.

- **`four_channels`**: general, newsletters, receipts and notifications, with RumoMail's descriptions.
- **`custom_channels`**: those and three the reader made (events, investors, dev), with one line of description each.
- **`habits`**: those and four the reader made (scene, runway, pile, shipyard) with *no* description. The model sees
  notes and examples learned from 120 mails of the `tune` split that the reader "moved" (`habits_learned.json`).

An answer is right when it is the mail's `channel` or one of its `also` channels, which fit equally well.

## Run it

```sh
export OPENROUTER_API_KEY=...
python3 bench.py run google/gemini-decision-2   # any model on OpenRouter
python3 bench.py table                          # score everything in results/
```

It needs Python 3.10 and nothing else. Models with a Decisions API are asked a choice question per mail. All others get the
chat prompt of RumoMail 0.6.1, with reasoning off. Ten mails go into one request. `models.json` lists the decisions models
whose names don't say so.

## How it was made

- **Mail.** Claude Haiku 5.5 invented 199 senders and 990 mails from generic descriptions (`build/write.py`). No real mail was
  used. Every address and link ends in `.example`. `build/assemble.py` drops mail that names a well-known brand.
- **Answers.** Claude Opus 5.5 read every mail in full and followed written rules (`build/rules.md`, `build/habits.md`). It never
  saw another model's answer. Asked again about 150 of them, it gave the same channel for 148.
- **Habits.** GPT-6 Luna wrote the notes with RumoMail's own code (`build/learn.py`).

## Limits

- Invented mail is tidier than real mail. Expect lower scores in a real Inbox.
- Claude wrote the mail and the answers, which may favour Claude Haiku. No person has checked the answers yet.
- RumoMail's prompt was tuned earlier on other mail, mostly with GPT-6 Luna, Gemini Decision 2 and Jev 1.16. None of that mail
  is in here, but another prompt could rank the models differently.
- Some answers are a matter of taste. Many of the mails most models got wrong are borderline, such as a survey after a hotel stay.
- The learned notes in `habits` are as the app would write them, flaws included: one puts payment alerts in `notifications`, where
  the reader wants them in `runway`. That costs every model points.
- Parallel's Decisions Fast looks things up on the web while it decides.
- Decisions Fast and SubQ Snap had no zero-retention endpoint at OpenRouter. All others were asked at one.

## Licence

Code: MIT. Mail, answers and results: [CC BY 4.0](https://creativecommons.org/licenses/by/4.0/), "RumoMail Channels, 2026".

Please keep the `test` split out of training data. Marker: `rumomail-channels-canary-baa13994-20bb-426f-a57d-24e3b8f72b1b`
