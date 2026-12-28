---
name: data-analysis
description: >-
  Work with tables from Excel, CSV, PDF or an export: totals, filters, comparisons, cleaning, charts.
  "tính tổng", "lọc file Excel", "thống kê", "đối chiếu hai bảng", "vẽ biểu đồ".
---

# Data analysis

## 1. Look before you count
- `read_file` opens XLSX, CSV and PDF directly. See the first and last twenty rows of every sheet: where the header is, what one row stands for, the units, sums in between, notes at the end.
- Excel dates come out as numbers (45999 is 2025-12-08) and formulas as their last saved value.
- "No extractable text" in a PDF means that it is a scan: ask for the original file or for pictures of the pages, which you can look at.
- Say in a sentence what you take the question to be and which columns answer it.

## 2. Count with a program, never in your head
Is Python there? `python -c "import pandas, openpyxl"`. A `python.exe` under WindowsApps alone is only a link to the Store.
- With pandas: write a short script file; `pd.read_excel(p, sheet_name=None, dtype=str)` first, then turn the columns you need into numbers and dates.
- Without Python: `Import-Csv` with `Group-Object` and `Measure-Object -Sum`, or Excel itself when it is installed:
```powershell
$xl = New-Object -ComObject Excel.Application; $xl.DisplayAlerts = $false
try { $wb = $xl.Workbooks.Open('C:\full\path\in.xlsx', 0, $true); $v = $wb.Worksheets.Item(1).UsedRange.Value2; $wb.Close($false) }
finally { $xl.Quit(); [void][Runtime.InteropServices.Marshal]::ReleaseComObject($xl) }
```

## 3. Traps
- `Import-Csv` gives text: "9" sorts behind "10". Turn it into a number first: `Sort-Object { [double]$_.so }`.
- 1.234,5 or 1,234.5? `[double]'1,5'` is 15 in PowerShell. Use `[double]::Parse($t, [Globalization.CultureInfo]'vi-VN')`; in pandas `thousands='.', decimal=','`.
- 03/04 is 3 April in Vietnam and 4 March in the USA. Look for a day above 12 to be sure.
- Phone numbers, tax codes and other ids lose their leading zeros as numbers: keep them as text.
- Broken accents: the CSV is not UTF-8. Try `-Encoding Default` or cp1258. Write CSV for Excel with a byte order mark (`Export-Csv -NoTypeInformation -Encoding UTF8`, in PowerShell 7 `utf8BOM`; pandas `utf-8-sig`).
- The same name with another space, capital or accent form is two names: trim, join blanks, bring to NFC.
- Total rows counted along, rows that are there twice, merged cells that are empty from the second row on, hidden rows and sheets.
- After joining two tables count the rows: more than before means a key that occurs twice.

## 4. Check
- Work out one total a second way, or compare it with a sum in the file. Take three rows and follow them by hand.
- How many rows went in, how many were left out, and why?
- A result that surprises is a mistake until it is explained.

## 5. Hand over
- First the answer with its figure and unit, then a small table, then how it was worked out and what was assumed. Round for reading, not for working.
- Never write over the user's file: put the result beside it under a new name and give the path.
- A chart only where it shows more than the table: bars to compare, a line over time, the axis from zero for bars, units, at most six colours. With matplotlib set `font.family` to Segoe UI so that accents hold, and look at the picture before you send it.
