---
name: writing-docs
description: >-
  Write or rework a text others will read: guide, README, report, letter, proposal, minutes, also as a Word or
  PDF file. "viết báo cáo", "soạn văn bản", "viết hướng dẫn", "sửa lại cho hay".
---

# Writing documents

1. Who reads it, what do they know, and what should they do or decide afterwards? How long may it be? If the user does not say, choose and name it in one line.
2. Gather the facts first: files, figures, earlier documents of the same kind. Take over their layout and tone. What is missing stays visible as `[cần bổ sung: …]`; never fill it with something invented.
3. The most important thing comes first: the result, the request, the decision. Then the reasons, then the details. Somebody who stops after the first paragraph should know what matters.
4. Write plainly: one thought to a sentence, the doer as subject, the verb early. No opening about how important the topic is, no closing that repeats it. Say a figure instead of "many", a date instead of "soon".
5. Headings that say something ("Cài đặt trong 5 phút", not "Giới thiệu"). Lists only for things of equal rank; a table to compare.
6. Read it once more as the reader: what would they ask? Take out every sentence nobody would miss. Check names, figures, dates and links against the source.

## By kind
- Guide: what one has at the end, what is needed, numbered steps with one action each and what is seen after it, then what to do when it goes wrong. Go through the steps yourself where you can, and run every command you print.
- README: what it is in two sentences, the quickest way to see it run, the usual commands, settings, where to ask. No list of everything.
- Report: result, reason, what follows from it, what is open; the method at the end.
- Minutes: decisions, tasks with a name and a date, open questions. Not who said what.
- Letter or mail: what is wanted in the first two sentences, one subject, how and by when to answer.
- Vietnamese official documents follow decree 30/2020/NĐ-CP: A4, Times New Roman 13 to 14, margins top and bottom 20 to 25 mm, left 30 to 35 mm, right 15 to 20 mm, with quốc hiệu and tiêu ngữ, number and sign, place and date, the subject line, "Nơi nhận" and the signature.

## As a file
- Markdown or text: `write_file`. To change a document that exists, edit only the passages in question.
- PUNI reads DOCX but cannot write it. With Word installed, write the text as HTML and let Word save it:
```powershell
$w = New-Object -ComObject Word.Application
try { $d = $w.Documents.Open('C:\full\path\in.html'); $d.SaveAs2('C:\full\path\out.docx', 16); $d.Close($false) }
finally { $w.Quit(); [void][Runtime.InteropServices.Marshal]::ReleaseComObject($w) }
```
  17 instead of 16 makes a PDF. Without Word: `pandoc in.md -o out.docx`, or python-docx, if one of them is there.
- Open the result again with `read_file` and see that everything is in it. Give the path, and never write over the original.
