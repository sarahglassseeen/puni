---
name: frontend-design
description: >-
  Make or restyle something people look at: web page, landing page, app screen, dashboard, HTML report or
  slides. "làm trang web", "thiết kế giao diện", "làm cho đẹp hơn", "responsive".
---

# Frontend design

## 1. Before the first line
- For whom is it, what should they do, and what must be plain within five seconds?
- In a project: look at two screens that exist and take over their components, colours, spacing and framework.
- Nothing there yet: decide in one line each. The mood (quiet, technical, playful, solemn …), one face for text and one for headings, one accent colour with a neutral scale, the spacing step (4 or 8 px), the corner radius, and one thing people will remember.
- Real text from the start, in the user's language. No lorem ipsum; no invented figures, quotes or customers. Mark what is missing as missing.

## 2. Build
- Nothing else said: one HTML file with its CSS and JS inside, which opens with a double click and needs no network. `<html lang="vi">`, `<meta charset="utf-8">`, the viewport tag.
- Vietnamese needs a face that has all its letters: Segoe UI, Be Vietnam Pro, Inter, Lexend, Roboto, Noto. In many display faces ế and ữ come from another font. Line height at least 1.5 for text and 1.2 for headings, or the stacked accents touch the line above.
- Text 16 px, lines of 45 to 75 characters, about five sizes in all (14, 16, 20, 28, 40).
- Make the order clear by space and size first, then by lines, boxes and colour. What belongs together stands closer together.
- Grid and flex, `clamp()` for sizes, nothing wider than a 360 px screen.
- Every state: hover, visible keyboard focus, pressed, disabled, loading, empty, error, very long text, no picture.
- Contrast of text 4.5:1, nothing said by colour alone, targets 40 px high on phones, real `<button>`, `<a>` and `<label>`, `prefers-reduced-motion`.
- Movement in one or two places, 150 to 250 ms, only `transform` and `opacity`.

## 3. What gives a machine away
Purple and blue gradients, glass, three equal cards with icons, emoji as icons, everything centred, a small badge above the headline, shadows on everything, "Empower your …". Take something that comes from the subject instead.

## 4. Look at it
Do not judge by the code. Photograph the page, look at the picture with `read_file`, repair, and look again:
```powershell
$page = 'C:\path\index.html'; $png = 'C:\path\shot.png'
$exe = 'msedge.exe','chrome.exe' | ForEach-Object { (Get-ItemProperty "HKLM:\SOFTWARE\Microsoft\Windows\CurrentVersion\App Paths\$_" -ErrorAction SilentlyContinue).'(default)' } | Where-Object { $_ } | Select-Object -First 1
Start-Process $exe -Wait -ArgumentList '--headless=new','--hide-scrollbars',"--user-data-dir=`"$env:TEMP\puni-shot`"",'--window-size=1280,900',"--screenshot=`"$png`"","`"file:///$($page -replace '\\','/')`""
```
A window narrower than 500 px is still laid out at 500. For a phone put `<iframe src="index.html" width="390" height="844">` into a helper page and photograph that.
Check: nothing cut off or on top of something else; the most important thing is seen first; accents are whole; it holds with long and with little text, wide and narrow.

## 5. Hand over
Where the file is and how to open it, what you assumed, and which texts or pictures are still missing.
