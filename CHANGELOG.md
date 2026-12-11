# ManhwaStudio — Changelog

Changes not yet released; new entries go under "Unreleased" (and "Не выпущено" in the Russian half). Every released version is in CHANGELOG_HISTORY.md: the release script moves each released block there.

## Unreleased

### New features
- **Watermark templates** — a new «Водяные знаки» tool in Cleaning: select 2-4 copies of a publisher's semi-transparent watermark on the pages (at least one on a light and one on a dark background), and the app finds the other copies on even backgrounds across the chapter and builds an exact template of the mark (its colour and opacity). Templates are kept in a library shared by all titles, can be extended from further chapters with the same mark, renamed and deleted. «Найти в главе» finds every copy of a template in the chapter on any background, marks each on its page (with its confidence under the box) and on the canvas scrollbar, and remembers them for the coming removal. Watermark removal with these templates comes later.

### Behaviour changes
- **Pages of different widths are no longer rescaled silently when stitching** — if the pages of a ribbon differ in width, stitching (also slicing automatically, by lines, by a chapter example or at uneven spots) stops and shows which pages differ; you can cancel, scale every page proportionally to the most common, the widest or the narrowest width (nothing is cropped), or split the ribbon where the width changes and process each part separately (not when slicing by a chapter example; a requested number of parts is shared among the pieces). In batch processing the stitch node gets the same choice; by default it stops with an error listing the pages.
- **Saving into a project refuses pages that are too large** — a stitched ribbon taller or larger than a project page can be shows in the New Project window as before, but saving it into a project's chapter or alternative version now stops with a message naming the pages and asking to slice the ribbon first, because the project could not open them; saving into a regular folder still works.
- **Old watermark tool removed** — the previous «Удаление водяных знаков» tool, its mark library and the «Водяной знак» source of «Сгенерировать маску» are gone; marks saved in the old library are not carried over to the new templates. Already downloaded watermark models stay listed in Settings › Models, where they can be deleted.

### Fixes
- **Ribbon stitching keeps every page whole** — stitching a ribbon (also when slicing it automatically, by lines, at uneven spots, or in batch processing) no longer loses part of a page or blurs the seam between pages: pages are joined edge to edge without trimming or blending. Slicing by a chapter example joins the pages the same way before cutting.

---

# ManhwaStudio — Список изменений

Ещё не выпущенные изменения; новые записи добавляются под «Не выпущено». Все выпущенные версии — в CHANGELOG_HISTORY.md: скрипт выпуска переносит туда каждый выпущенный блок.

## Не выпущено

### Новые возможности
- **Шаблоны водяных знаков** — новый инструмент клина «Водяные знаки»: выделите на страницах 2–4 копии полупрозрачного знака издателя (хотя бы одну на светлом и одну на тёмном фоне), и программа сама найдёт остальные копии на ровном фоне по главе и построит точный шаблон знака (его цвет и прозрачность). Шаблоны хранятся в общей библиотеке для всех тайтлов, их можно дополнять из следующих глав с тем же знаком, переименовывать и удалять. «Найти в главе» находит все копии знака по шаблону в главе на любом фоне, отмечает каждую на странице (с уверенностью под рамкой) и на полосе прокрутки холста и запоминает их для будущего удаления. Удаление знаков по шаблонам появится позже.

### Изменения поведения
- **Страницы разной ширины больше не масштабируются молча при сшивке** — если страницы ленты разной ширины, сшивка (в том числе с автоматической нарезкой, по линиям, по примеру главы и только в неровных местах) останавливается и показывает, какие страницы отличаются; можно отменить, пропорционально масштабировать все страницы до самой частой, самой широкой или самой узкой ширины (ничего не обрезается) или разделить ленту там, где меняется ширина, и обработать каждую часть отдельно (кроме нарезки по примеру главы; заданное число частей делится между кусками). В пакетной обработке у узла сшивки тот же выбор; по умолчанию он останавливается с ошибкой и списком страниц.
- **Сохранение в проект отказывается от слишком больших страниц** — склеенная лента выше или больше допустимой страницы проекта по-прежнему видна в окне нового проекта, но её сохранение в главу проекта или в альтернативную версию теперь останавливается с сообщением, какие страницы слишком велики, и просьбой сначала нарезать ленту, потому что проект не смог бы их открыть; сохранение в обычную папку работает как раньше.
- **Старый инструмент водяных знаков удалён** — прежний инструмент «Удаление водяных знаков», его библиотека знаков и источник «Водяной знак» в «Сгенерировать маску» убраны; знаки из старой библиотеки в новые шаблоны не переносятся. Уже скачанные модели водяных знаков остаются в Настройки › Модели, где их можно удалить.

### Исправления
- **Сшивка ленты сохраняет страницы целиком** — при сшивке ленты (в том числе с автоматической нарезкой, по линиям, только в неровных местах и в пакетной обработке) больше не теряется часть страницы и не размывается стык между страницами: страницы стыкуются встык, без обрезки и смешивания. Нарезка по примеру главы перед разрезанием склеивает страницы так же.
