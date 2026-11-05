/*
File: crates/ms-text-render/examples/font_corpus/texts.rs

Purpose:
Fixed text pools the generator draws case texts from: English and Russian comic-bubble
phrases (shouts, whispers, questions, numbers, «»—… punctuation), longer paragraphs,
right-to-left samples and the fallback probe.

Notes:
The pools are part of the corpus definition only at `generate` time: the chosen text is
copied into the manifest, so editing a pool later never changes an existing corpus.
*/

/// Short English bubble phrases.
pub const EN_PHRASES: &[&str] = &[
    "WHAT?!",
    "No way... You can't be serious!",
    "Get down!",
    "I told you — never come back here.",
    "BOOM!!",
    "Hey, wait for me!",
    "Is that... a dragon?",
    "Hmm. Interesting.",
    "We have 3 minutes left. Move it!",
    "\"Trust me,\" he said. Famous last words.",
    "AAAAAARGH!!!",
    "Thank you... really.",
    "Level 99? That's impossible!",
    "Don't you DARE touch her!",
    "...Who's there?",
    "It's 7:45 p.m. on May 12th, 2026.",
    "Ha! Ha-ha-ha!",
    "Run, Forrest! RUN!",
    "Shh... they'll hear us.",
    "Fine. Have it your way.",
    "My name is Kael, and I'm the last of my clan.",
    "That costs $1,250? Are you kidding me?",
    "Wait — what did you just say?",
    "Ugh... my head...",
    "THIS ENDS NOW!",
    "We'll meet again; I promise.",
    "Did you hear that? (Something's moving.)",
    "Okay, okay! I give up!",
];

/// Short Russian bubble phrases.
pub const RU_PHRASES: &[&str] = &[
    "ЧТО?!",
    "Не может быть... Ты шутишь?",
    "Ложись!",
    "Я же говорил — не возвращайся сюда.",
    "БАХ!!",
    "Эй, подожди меня!",
    "Это что... дракон?",
    "Хм. Любопытно.",
    "У нас осталось 3 минуты. Шевелись!",
    "«Доверься мне», — сказал он. Знаменитые последние слова.",
    "А-А-А-А-А!!!",
    "Спасибо... правда.",
    "Девяносто девятый уровень? Невозможно!",
    "Только посмей её тронуть!",
    "...Кто здесь?",
    "Сейчас 19:45, двенадцатое мая 2026 года.",
    "Ха! Ха-ха-ха!",
    "Беги! БЕГИ!",
    "Тсс... они нас услышат.",
    "Ладно. Будь по-твоему.",
    "Меня зовут Каэль, и я последний из своего клана.",
    "Это стоит 1250 ₽? Вы издеваетесь?",
    "Стой — что ты сейчас сказал?",
    "Ох... моя голова...",
    "ЭТОМУ ПРИШЁЛ КОНЕЦ!",
    "Мы ещё встретимся; обещаю.",
    "Слышал? (Что-то шевелится.)",
    "Ну всё, всё! Сдаюсь!",
    "Съешь же ещё этих мягких французских булок, да выпей чаю.",
    "Ёлки-палки, опять всё сначала?!",
];

/// Longer English paragraphs (narration boxes and long speech bubbles).
pub const EN_PARAGRAPHS: &[&str] = &[
    "Three hundred years ago, the kingdom of Aldor fell in a single night. No one remembers why — only that the sky turned red, and the rivers ran backwards until dawn.",
    "Listen to me carefully. When the bell rings, you take the east stairs, not the west ones. Count to twenty, then open the door. Whatever you hear behind you... don't look back.",
    "I spent my whole life believing I was ordinary. Then, on my seventeenth birthday, a stranger knocked on the door and handed me a sword older than the city itself.",
    "The tournament has 64 contestants, 7 rounds and exactly one rule: the last one standing wins. Simple, right? Well — not when half of them can breathe fire.",
    "You think strength is about muscles? Wrong. Strength is getting up again after the hundredth fall, when everyone, even you, has stopped believing.",
    "Dear diary: today the teacher called me \"hopeless\" in front of the whole class. Tomorrow, I'll show them. Tomorrow, everything changes!",
    "Data shows a 37.5% increase in anomalies since Monday. Sector C-12 is offline, and the backup generator is... well, let's just say it's \"creative\".",
    "Somewhere beyond the mountains, a light flickered — once, twice — and went dark. The old watchman sighed, put on his coat, and started walking.",
];

/// Longer Russian paragraphs.
pub const RU_PARAGRAPHS: &[&str] = &[
    "Триста лет назад королевство Альдор пало за одну ночь. Никто уже не помнит почему — только то, что небо стало красным, а реки до самого рассвета текли вспять.",
    "Слушай внимательно. Когда зазвонит колокол, иди по восточной лестнице, а не по западной. Досчитай до двадцати и открой дверь. Что бы ты ни услышал за спиной... не оборачивайся.",
    "Всю жизнь я считал себя самым обычным человеком. А в мой семнадцатый день рождения незнакомец постучал в дверь и вручил мне меч старше самого города.",
    "В турнире 64 участника, 7 раундов и ровно одно правило: побеждает последний, кто устоит на ногах. Просто, правда? Ну — не тогда, когда половина из них дышит огнём.",
    "Думаешь, сила — это мышцы? Ошибаешься. Сила — это подняться после сотого падения, когда все, даже ты сам, уже перестали верить.",
    "Дорогой дневник: сегодня учитель назвал меня «безнадёжным» перед всем классом. Завтра я им покажу. Завтра всё изменится!",
    "Данные показывают рост аномалий на 37,5% с понедельника. Сектор В-12 отключён, а резервный генератор... скажем так, работает «творчески».",
    "Где-то за горами мигнул огонёк — раз, другой — и погас. Старый сторож вздохнул, накинул тулуп и зашагал в темноту, превозмогая сонливость и достопримечательную усталость.",
];

/// Characters outside most display fonts: the fallback / missing-glyph probe of slot 8.
pub const FALLBACK_PROBE: &str = "…—«»№€₽½→ ΑΩαω ★♪ 한국어 漢字 ❤";

/// Hebrew right-to-left samples (extras).
pub const HEBREW_SAMPLES: &[&str] = &["שלום עולם! מה שלומך?", "אני לא מאמין... זה באמת קרה?"];

/// Arabic right-to-left samples (extras).
pub const ARABIC_SAMPLES: &[&str] = &["مرحبا بالعالم! كيف حالك؟", "لا أصدق... هل حدث هذا حقا؟"];
