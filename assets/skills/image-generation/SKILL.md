---
name: image-generation
description: >-
  Make a picture from a description: "vẽ", "tạo ảnh", "làm logo", "poster", "minh hoạ", "generate an image".
---

# Making pictures

The tool is `generate_image`. When it is not among your tools it is switched off: the user can switch it on in `config.json` under `tools.imageGeneration` (`enabled: true`, a `provider` that has a key, such as openai, gemini or openrouter, and a `model` if wanted) and then type `/restart`. Say that, instead of describing a picture.

1. What is it for? That gives the format: wallpaper 16:9, phone screen 9:16, portrait or icon 1:1, a printed page 3:4. Ask only when nothing can be guessed; else make one and say what you chose.
2. Write the prompt as sentences, not as a row of keywords, best in English:
   - the subject, with the two or three things that make it this one
   - what it does, and where
   - the view: close or far, from which side, where room stays free
   - the kind of picture: photo, watercolour, flat vector, ink, 3D
   - light, colours, mood
   - words that have to be in it, in quotes and short. Most models break Vietnamese accents: leave room, and put the text on it afterwards
   - what must not be there
3. `count` 2 when the user wants to choose, else 1. `aspect_ratio` from step 1.
4. Send it with the `message` tool, the paths in `media`, and one sentence. No paths and no technical details in the text.
5. Where something has to be right (words, how many, hands), look at the picture with `read_file`, and make it once more with a clearer prompt when it is not.

## Changing a picture
The tool cannot start from a picture. For "the same, but brighter" repeat the whole prompt with the change, and say that it will be similar, not the same. To crop, scale or convert, write a script (Pillow, or System.Drawing in PowerShell).

## Not with this tool
- Charts from figures: a picture model invents them. Open the skill `data-analysis`.
- Real people in scenes that never happened; logos and characters of others passed off as the user's own.
