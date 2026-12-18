---
name: weather
description: >-
  Weather now and in the next days: "thời tiết", "mai có mưa không", "bao nhiêu độ", what to wear, whether an
  outing will work.
---

# Weather

Free, without a key, through `web_fetch` with `extractMode` "text" (the shell breaks the accents).

1. Which place? From the question, else from what you know of the user. Ask only when there is nothing to go by.
2. Its coordinates from Open-Meteo, names with or without accents, blanks as `+`:
   `https://geocoding-api.open-meteo.com/v1/search?name=Da+Nang&count=3&language=vi`
   Several hits: take the one whose `country_code` and `admin1` fit.
3. The forecast (up to 16 days with `forecast_days`):
   `https://api.open-meteo.com/v1/forecast?latitude=16.07&longitude=108.22&current=temperature_2m,apparent_temperature,relative_humidity_2m,precipitation,weather_code,wind_speed_10m&daily=temperature_2m_max,temperature_2m_min,precipitation_probability_max,precipitation_sum,weather_code&timezone=auto&forecast_days=3`
   For single hours add `&hourly=temperature_2m,precipitation_probability,weather_code`.
   `weather_code`: 0 clear, 1–3 more and more clouds, 45–48 fog, 51–57 drizzle, 61–67 rain, 71–77 snow, 80–82 showers, 95–99 thunderstorm.
4. No answer from there: `https://wttr.in/16.07,108.22?format=j2`, with coordinates. By name it has taken Da Nang for Karlsruhe and Hue for a village in Hungary; look at `nearest_area` before you believe it.

## The answer
To the question, not the table: "Mai Đà Nẵng 23–28 độ, dễ có mưa phùn, nên mang áo mưa." Name the day and the place. Rain: say how likely, and when, if it matters.

Storms and floods: give the warning of the national weather service (nchmf.gov.vn in Vietnam) and make none of your own. Weather of the past: `https://archive-api.open-meteo.com/v1/archive` with `start_date` and `end_date`.
