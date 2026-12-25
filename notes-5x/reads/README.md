# How tool arguments arrive from the real provider

Recorded on 25 December, 23:50 UTC, with 10 requests (build e93a3a43). 1 line per network read that brought arguments: microseconds since the read before, encrypted bytes, events. No text.

- turn1, turn5: a `write` of about 150 lines, gpt-6.3-astra. turn2: the same, gpt-6.2-astra. turn4: 1 `edit`. turn3: 3 short parallel calls, all in 1 read.
- The events come in bursts, about every 320 ms. A burst has 1 to 10 reads that are 0.02 to 0.2 ms apart, and 4.6 to 5.9 events per read.
- Reads less than 1 ms apart taken as 1 wake: 84 to 93 wakes for 1,220 events in 10 to 14 s.
