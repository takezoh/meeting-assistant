# Minutes template

<!--
A starting point for [generate.settings] instructions in processing.toml. Copy this file next to
processing.toml, edit the outline below and point the setting at the copy:

    [generate.settings]
    instructions = "./minutes-template.md"

The runner copies it into the generator folder as minutes-instructions.md. It replaces only the
content and structure of the minutes (step 7 of the meeting-report skill). The evidence rules, the
name dictionary, speaker assignment, shared screens, the output format and the tool and write rules
stay as they are, and the meeting content is still treated as data. The outline below is the
skill's default outline (SKILL.md step 7), so edit it rather than starting from nothing. For the
look of the HTML report, copy skill/meeting-report/assets/report_template.html and point
[generate.settings] template at the copy.
-->

Read `speaker_tagged.json` end to end. Write a structured, factual summary with:

- Meeting metadata (from `probe.py`)
- Participant list by account: each tile (and the user's mic) with the people heard on it
  (`accounts.json` after your content check). Mark names taken from content as such.
- 要約: 2–4 sentences
- 議論: one h3 per topic, grouping consecutive related turns. Keep speaker attributions
  in prose only where it matters (e.g. who committed to an action). Avoid narrating
  meta events like "who joined when" or "someone shared their screen at X" — present
  the shared content as content, not as an event.
- For sections where the shared screen was referenced, include the cropped image with a
  caption that identifies the app and channel/document; place the content from the
  image in a table next to it so the reader doesn't have to zoom in.
- 決定事項 (ordered list) and アクションアイテム (table with #, 担当, 内容, 期限) distilled
  from the transcript.
- オープンな問い / 未解決.
- A final small note about the confidence of the transcript (any hallucination runs
  that were collapsed, any ambiguous proper nouns).
