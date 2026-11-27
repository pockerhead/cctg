# rune-client: spike rune как UI-стек клиента (TASK-098)

Одноразовый spike на ветке `research/rune-spike`, в `main` до вердикта не идёт. Свой cargo workspace, в корневой workspace cctg не входит.

Состояние на 2026-11-27: агентская часть сделана (headless, без окон на экране). Шаги пользователя U1-U6 (живые окна, телефоны, Telegram Mini App) ещё не запускались, CI-прогон будет после push. Клетки, которые ждут пользователя или CI, так и помечены.

## Пин rune

- rune `https://github.com/anomalyco/rune`, ветка `dev`, rev `dacf5d89ba56939c5ff2565c7e6a2983f7f7e276` (2026-11-27, в нём фикс macOS-сборки #2651), toolchain 1.99.1 (`rust-toolchain.toml`). До него пин был `9983027377bb666599b34c803adefc6e968e6b9b`: на нём CI-джоба macOS не собирала сам rune (E0061 в `window/host/lifecycle.rs`). Список патчей и `wasm-bindgen` между этими rev не менялись. Доказательства критериев 1, 4, 6, 7, 9, 10 сняты на `9983027`; на `dacf5d8` заново прошли тесты, fmt, clippy (native и wasm), `rune check` и один замер критерия 2.
- `[patch.crates-io]`, 8 записей, все на тот же URL и rev: `wgpu-hal`, `naga`, `winit`, `sctk-adwaita`, `parley_engine`, `accesskit_windows`, `accesskit_atspi_common`, `accesskit_macos`. `tiny-skia-path` у rune это path-зависимость `rune-text`, не патч.
- `Cargo.lock` засеян копией `Cargo.lock` rune на этом rev, затем `cargo update --workspace`. Ни один crates.io-пакет не сдвинулся, добавились только git-пакеты rune (`evidence/c5/lock-seed.txt`). Свежий `generate-lockfile` берёт `wasm-bindgen 0.2.130`, и `--precise 0.2.129` после него не проходит, поэтому только засев.
- В lock: `wasm-bindgen 0.2.129`, `js-sys`/`web-sys 0.3.106`, `wgpu 30.0.1`. `ci/check_rune_pins.py --rune-manifest ci/rune-Cargo.toml --wasm-bindgen-cli 0.2.129`: "Rune pins agree", exit 0 (`evidence/c5/pins.txt`).

## Критерии

| # | критерий | результат | доказательство |
|---|---|---|---|
| 1 | `rune dev` hot edit без рестарта, Windows 11 | **partial**: restart сохраняет state, save→кадр 8-9 с при `-j 1`; hot patch на Windows не работает (dx 0.7.10). Это вне формулировки Q1 (см. ниже), финальное решение за пользователем | `evidence/c1/hot.txt`, `restart-times.txt`; offset прокрутки через рестарт headless (включая верх списка): `tests/persist.rs`; сохранение state при живом рестарте: pending U1 |
| 2 | 5000 сообщений разной высоты: скролл, память | **pass**: медиана p95 кадров скролла 2.901 мс (порог Q3 8 мс), пик private 386 MiB при 5000 против 374 MiB при 500 | `evidence/c2/numbers-rich.md` (фикстура с code/diff/GFM), `evidence/c2/numbers.md` (без них, 1.544 мс); на rev `dacf5d8` один прогон: 2.733 мс, 387 MiB (`evidence/c2/numbers-dacf5d8.md`); CI-прогон на Linux: pending push |
| 3 | IME (кириллица, японский), paste/copy | **pass headless**: preedit не отправляет Enter, commit `日本語`, CRLF в paste нормализуется, копирование выделения внутри сообщения; живой Microsoft IME: pending U1 | `tests/headless.rs` (`ime_japanese`, `cyrillic_and_paste`, `copy_inside_message`) |
| 4 | brief/full, одна колонка на узком экране | **pass**: brief и full различаются деталями инструментов; 320/360/390/430 pt дают одну колонку с нижними вкладками | `evidence/c4/brief.png`, `full.png`, `narrow-360.png`, `narrow-390x844.png`; `brief_vs_full`, `narrow_one_column` |
| 5 | воспроизводимая CI-сборка пина: Windows, macOS, Linux, wasm | **pending push**: прогон 46052151649 на `9983027`: Windows, Linux, wasm, web-smoke и pages зелёные, macOS падал на сборке rune (баг upstream, исправлен в `dacf5d8`); прогон на новом пине после push. Локально lock и пины сходятся, `cargo clippy` под wasm чистый | `evidence/c5/`; https://github.com/pockerhead/cctg/actions/runs/46052151649 |
| 6 | прозрачное topmost click-through overlay-окно | **pass headless** (прозрачность: углы `(0,0,0,0)`, пет `(136,195,249,217)`); topmost и проход кликов в окно ниже: pending U3 | `evidence/c6/alpha.txt`, `overlay.png` |
| 7 | web: размер wasm, Android Chrome, iOS Safari, WebGL2 fallback | **агентская часть pass**: wasm 12.5 MB raw, 4.5 MB gzip, 3.2 MB brotli (локально, без wasm-opt), страница своя, MIME `application/wasm`; браузерный smoke WebGPU/WebGL2 и `?scene=`: pending push; телефоны: pending U5 | `evidence/c7/sizes.txt`, `serve.txt`, `ci/web-smoke.mjs` |
| 8 | тот же web-билд как Telegram Mini App | **pending U6** | `web/index.html` (`?tg=1`) |
| 9 | матовое стекло с backdrop blur над full-window шейдером | **pass headless**: blur виден (дисперсия яркости в 4-10 раз ниже, чем без blur), кольцо рисуется, p95 кадра 1.57 мс с четырьмя blur; живой Acrylic над рабочим столом, свет за указателем, frame time: pending U4; телефон: pending U5 | `evidence/c9/numbers.md`, `blur_check.txt`, `ring_diff.txt`, `glass.png`, `glass-noblur.png`, `glass-ring.png` |
| 10 | клавиатура без мыши, богатый code/diff/GFM | **pass headless**: Tab/Shift-Tab по 4 регионам с кольцом фокуса, j/k и стрелки, Enter открывает сессию в списке сессий (в ленте Enter ничего не делает: раскрытия отдельного сообщения в спайке нет, вид brief/full общий), Escape из ленты назад к списку, Ctrl+K палитра на `rune_kit::Combobox` (фаззи-ранжирование), Allow/Deny и ответы в доке, `Chord` (Cmd на macOS); `DiffView` split и unified со словами, 9 языков fence, GFM; порог критерия 2 держится с этой фикстурой | `evidence/c10/keys-focus.txt`, `keys-palette.png`, `keys-dock.png`, `rich.png`, `rich-narrow.png`; 9 тестов в `tests/headless.rs` |

Числа критериев 2 и 9 сняты headless на одной машине (Windows 11, RTX 4070 Ti, Dx12, профиль `perf`). Это CPU-время кадра (encode и submit), без GPU и presentation. Живой frame time это U4.

### Критерий 1 и правило Q1

Q1: hot работает → pass; hot не работает, а restart с сохранением state и save→кадр ≤ 5 с → partial; живой перезагрузки нет совсем → fail. Замер попал мимо всех трёх: hot не работает, restart есть, но 8-9 с. В таблице стоит partial с этой оговоркой, нового порога здесь нет. Решение за пользователем.

- Hot (`evidence/c1/hot.txt`): когда view жил в lib, патчи приходили, но картинка не менялась (dx патчит только tip-крейт); после переноса view в bin (`src/app.rs` через `include!` в `lib.rs` и `main.rs`) первый же патч, дошедший до view, ронял приложение (stack overflow, `0xc00000fd`); свежая сессия `rune dev` не собрала fat binary (`rust-lld: unknown file type`). `rune doctor` сам предупреждает, что hot на Windows экспериментальный.
- Restart: 9538, 9170, 8653, 7825, 8539 мс (медиана 8653), из них компиляция 4.8-6.0 с при `-j 1` (правило машины). Без `-j 1` компиляция короче, но это не замерено.
- Доказательство с одной машины и одного дня. CI `rune dev` не запускает, поэтому ни регресс restart, ни починку hot на другой ОС он не поймает.

## Найденное для апстрима (issues, не PR)

- Hot на Windows с dx 0.7.10: stack overflow на первом патче, дошедшем до view; `Failed to generate fat binary: rust-lld: ... libdeps-*.a: unknown file type` в новой сессии.
- `web-build.sh` под Git Bash не вычищает домашний путь из wasm: remap идёт по `$HOME` в POSIX-виде Git Bash (`/c/...`), а rustc видит тот же каталог в Windows-виде (`C:\...`), и они не совпадают. Локальный wasm с этой машины публиковать нельзя, Pages собираются на Linux-раннере.
- ICU4X в debug-сборке на Windows: `No segmentation model for complex script: Chinese/Japanese`. Японский рисуется и вводится, деление на слова (двойной клик, переход по словам) может откатываться.
- `virtual_rows` коммитит при сдвиге смонтированного окна (примерно раз на высоту viewport), сами кадры скролла не коммитят (`scroll_commits_only_on_window_moves`). Не баг, но стоит знать.
- `DiffView` не отдаёт высоту контента, высоту блока пришлось оценивать.

## Вердикт

**Предварительно rune.** По правилу "провал 1-3 или 7 = makepad 2.0, затем Slint 1.18" провала среди 2, 3 и агентской части 7 нет. Окончательный вердикт ждёт:

1. решения пользователя по критерию 1 (partial вне формулировки Q1: hot не работает, restart 8-9 с);
2. U1 (живой IME и сохранение state при рестарте) и U5 (телефоны: мягкая клавиатура, кириллица, скролл списка пальцем, WebGL2 fallback);
3. зелёного CI-прогона (критерий 5 и браузерный smoke критерия 7).

Если любой из них провалится, следующий кандидат makepad 2.0.

## Как запустить

Из `spikes/rune-client/`, на машине пользователя с `CARGO_TARGET_DIR=<repo>/target`, `CARGO_PROFILE_DEV_DEBUG=0`, `CARGO_BUILD_JOBS=1`:

- тесты: `cargo test --locked -j 1 -- --test-threads 1`;
- снимок без окна: `cargo run -j 1 --bin rune-client -- --scene brief --snap brief.png --tree brief.json --settle --size 1280x800` (сцены `brief`, `full`, `narrow-360`, `glass`, `rich`, `list-500`, `list-5000`);
- замер списка: `cargo build --profile perf --locked -j 1 --bin rune-client`, затем `rune-client --scene list-5000 --script scripts/scroll.json --frames 1200 2> run-5000-1.txt.err` и `python3 scripts/frame_stats.py out.md run-5000-1.txt` (exit 1 при p95 > 8 мс);
- web: `bash scripts/web.sh <out>` в Git Bash; страница понимает `?cpu=off|only|auto`, `?scene=<name>`, `?tg=1`.

Окна (U1, U3, U4) и телефоны (U5, U6) запускает пользователь.
