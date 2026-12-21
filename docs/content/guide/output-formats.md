+++
title = "Output formats"
description = "Choose how urx presents your results. Plain text is the default, with one URL per line."
toc = true
weight = 8

[extra]
output_sample = true
+++

## Format reference

| Format | Structure | Name |
| --- | --- | --- |
| Plain text | One URL per line | `plain` |
| JSON | An array of records | `json` |
| JSON Lines | One record per line | `jsonl` |
| CSV | Rows with a header | `csv` |
| Wordlist | A list of terms | `wordlist` |

## Choosing a format

Use plain text for a readable list or CSV for a spreadsheet. JSON keeps
all the records in one document. JSON Lines lets a reader process each
record independently.
