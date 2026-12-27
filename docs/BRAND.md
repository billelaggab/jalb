# Brand Identity

## 1. Foundation

**Name:** Jalb
**Arabic name:** جَلْب
**Meaning:** fetching, bringing something to you
**Pronunciation:** /dʒalb/

**Tagline:** Paste. Pick. Done.
**Arabic tagline:** الصق، اختر، وانتهى.

**Description:** A fast, clear desktop downloader for videos, images and files.

**Audience:** everyday users who want a simple tool, with advanced options for
those who need them.

| Value | Meaning |
|---|---|
| Simple | The common task takes as few steps as possible |
| Honest | Show real progress and clear errors |
| Private | No accounts, ads or tracking |
| Reliable | Never lose the queue or corrupt a file |

**Personality:** calm, capable and direct. Not playful, not corporate.

## 2. Logo

A downward arrow landing in a tray, inside a rounded square. It expresses the
meaning of the name: something being brought to you.
Source file: `assets/logo.svg`.

- **Clear space:** at least 1/4 of the logo width on every side.
- **Minimum size:** 16 px.
- **Wordmark:** "Jalb" in Inter SemiBold, capital J. Arabic: "جَلْب" in Alyamama SemiBold.
- **Don't:** stretch, rotate, add shadows or recolor outside the palette.
- **RTL:** the logo mark is not mirrored.

## 3. Colors

| Token | Light | Dark | Use |
|---|---|---|---|
| `primary` | `#C2410C` | `#FB923C` | Main actions, progress |
| `on-primary` | `#FFFFFF` | `#111418` | Text on primary |
| `background` | `#FFFFFF` | `#111418` | Window |
| `surface` | `#F3F4F6` | `#1B2027` | Cards, sidebar |
| `border` | `#D1D5DB` | `#343B45` | Dividers |
| `text` | `#111827` | `#F3F4F6` | Main text |
| `text-muted` | `#4B5563` | `#9CA3AF` | Secondary text |
| `success` | `#15803D` | `#4ADE80` | Completed |
| `warning` | `#854D0E` | `#FACC15` | Paused, attention |
| `error` | `#B91C1C` | `#F87171` | Failed |
| `info` | `#1D4ED8` | `#60A5FA` | Fetching, processing |

Status is never shown by color alone; pair it with an icon or label.

## 4. Typography

| Use | Font |
|---|---|
| Latin | Inter |
| Arabic | Alyamama |
| Logs, paths, URLs | JetBrains Mono |

| Style | Size / line height | Weight |
|---|---|---|
| Title | 20 / 28 | 600 |
| Heading | 16 / 24 | 600 |
| Body | 14 / 20 | 400 |
| Caption | 12 / 16 | 400 |

Arabic text may need more line height. Bundle fonts with their license files.

## 5. Layout and Shape

- **Spacing scale:** 4, 8, 12, 16, 24, 32 px
- **Corner radius:** 6 px controls, 10 px cards, 14 px dialogs
- **Borders:** 1 px
- **Shadows:** dialogs and menus only

## 6. Icons

[Lucide](https://lucide.dev) icons, 16 or 20 px, in the current text color.
Icon-only buttons need a tooltip.

## 7. Components

| Component | Rules |
|---|---|
| Primary button | Filled `primary`, one per view |
| Secondary button | `border` outline |
| Destructive action | `error` color, confirm if data is deleted |
| Progress bar | 6 px, colored by status |
| Download card | Thumbnail, title, progress, details, controls |
| Empty state | Icon, one sentence, one action |

## 8. Motion

Transitions last 120–200 ms with ease-out. Motion explains a change and is
never decoration. Respect reduced-motion preferences where available.

## 9. Voice and Tone

- Use short, plain sentences.
- Say what happened and what the user can do.
- Don't blame the user or show raw errors first.

| Avoid | Prefer |
|---|---|
| "Error 403!" | "The site refused the download. The link may have expired." |
| "Are you sure?" | "Cancel and delete the partial file?" |
| "Oops! Something broke" | "The download failed. Try again." |

Arabic uses clear Modern Standard Arabic. In Arabic text, the product name may
be written "جَلْب"; external tool names stay in Latin.

## 10. Accessibility and Localization

- Languages: English (default and fallback), Arabic, French.
- French tagline: "Collez. Choisissez. Terminé." Address the user as "vous".
- French text is often longer than English; layouts must not truncate it.
- Text contrast of at least 4.5:1.
- Every action is reachable by keyboard, with a visible focus ring.
- Layouts mirror in Arabic. URLs, paths and code stay left-to-right.
- Keep UI strings in translation files, not in code.