# ManhwaStudio — Changelog

Changes not yet released; new entries go under "Unreleased" (and "Не выпущено" in the Russian half). Every released version is in CHANGELOG_HISTORY.md: the release script moves each released block there.

## Unreleased

### New features
- **Watermark templates** — a new «Водяные знаки» tool in Cleaning: select 2-4 copies of a publisher's semi-transparent watermark on the pages (at least one on a light and one on a dark background), and the app finds the other copies on even backgrounds across the chapter and builds an exact template of the mark (its colour and opacity). Templates are kept in a library shared by all titles, can be extended from further chapters with the same mark, renamed and deleted. Watermark removal with these templates comes later.

### Behaviour changes
- **Old watermark tool removed** — the previous «Удаление водяных знаков» tool, its mark library and the «Водяной знак» source of «Сгенерировать маску» are gone; marks saved in the old library are not carried over to the new templates. Already downloaded watermark models stay listed in Settings › Models, where they can be deleted.

---

# ManhwaStudio — Список изменений

Ещё не выпущенные изменения; новые записи добавляются под «Не выпущено». Все выпущенные версии — в CHANGELOG_HISTORY.md: скрипт выпуска переносит туда каждый выпущенный блок.

## Не выпущено

### Новые возможности
- **Шаблоны водяных знаков** — новый инструмент клина «Водяные знаки»: выделите на страницах 2–4 копии полупрозрачного знака издателя (хотя бы одну на светлом и одну на тёмном фоне), и программа сама найдёт остальные копии на ровном фоне по главе и построит точный шаблон знака (его цвет и прозрачность). Шаблоны хранятся в общей библиотеке для всех тайтлов, их можно дополнять из следующих глав с тем же знаком, переименовывать и удалять. Удаление знаков по шаблонам появится позже.

### Изменения поведения
- **Старый инструмент водяных знаков удалён** — прежний инструмент «Удаление водяных знаков», его библиотека знаков и источник «Водяной знак» в «Сгенерировать маску» убраны; знаки из старой библиотеки в новые шаблоны не переносятся. Уже скачанные модели водяных знаков остаются в Настройки › Модели, где их можно удалить.
