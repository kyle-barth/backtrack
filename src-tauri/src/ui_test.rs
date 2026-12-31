//! Checks over the pages' CSS for a cost that comes back silently: while any CSS animation runs, WebView2 draws the
//! page at the monitor's refresh rate (360 times a second here), even a stepped animation on an 8-pixel dot. v0.4.0's
//! pulsing recording dot took ~21% of the GPU that way, all day, in the tray behind a game. And the corner pop-up is
//! drawn over the game itself.

const INDEX: &str = include_str!("../../ui/index.html");
const TOAST: &str = include_str!("../../ui/toast.html");
const APP: &str = include_str!("../../ui/app.js");

/// The only rules allowed an animation that repeats forever: each is on an element that's only there for a moment.
const FOREVER_OK: [(&str, &str); 4] = [
    (".spin", "loading spinners: the first library scan, a button waiting for its answer, the Recycle Bin check"),
    (".saved.busy svg", "the editor's \"Saving edits…\" icon, from an edit until the save answers (under a second)"),
    (".rec-dot.starting", "the recording dot while the replay buffer starts, a second or two"),
    (".lane-a.loading::after", "an editor waveform lane's shimmer until that waveform is decoded"),
];

/// Every declaration in a page's `<style>` blocks, as (selector, property, value), without comments.
fn declarations(html: &str) -> Vec<(String, String, String)> {
    let mut css = String::new();
    let mut rest = html;
    while let Some(i) = rest.find("<style") {
        let block = &rest[i..];
        let open = block.find('>').expect("<style>") + 1;
        let close = block.find("</style>").expect("</style>");
        css.push_str(&block[open..close]);
        css.push('\n');
        rest = &block[close..];
    }
    let mut out = Vec::new();
    let mut blocks: Vec<String> = Vec::new();
    let mut buf = String::new();
    let mut quote = None;
    let mut chars = css.chars().peekable();
    while let Some(c) = chars.next() {
        if let Some(q) = quote {
            buf.push(c);
            if c == q {
                quote = None;
            }
            continue;
        }
        match c {
            '/' if chars.peek() == Some(&'*') => {
                chars.next();
                let mut prev = ' ';
                for c in chars.by_ref() {
                    if prev == '*' && c == '/' {
                        break;
                    }
                    prev = c;
                }
            }
            '"' | '\'' => {
                quote = Some(c);
                buf.push(c);
            }
            '{' => {
                blocks.push(buf.split_whitespace().collect::<Vec<_>>().join(" "));
                buf.clear();
            }
            ';' | '}' => {
                if let (Some(sel), Some((p, v))) = (blocks.last(), buf.split_once(':')) {
                    out.push((sel.clone(), p.trim().to_lowercase(), v.trim().to_string()));
                }
                buf.clear();
                if c == '}' {
                    blocks.pop();
                }
            }
            _ => buf.push(c),
        }
    }
    out
}

/// The selectors in a selector list.
fn selectors(list: &str) -> Vec<String> {
    list.split(',').map(|s| s.split_whitespace().collect::<Vec<_>>().join(" ")).collect()
}

/// The parts of an animation or transition value (one per comma, not counting commas inside brackets), each split
/// into words with bracketed arguments dropped: "in .28s cubic-bezier(.2, .8, .2, 1) forwards" → in .28s cubic-bezier forwards.
fn parts(value: &str) -> Vec<Vec<String>> {
    let (mut out, mut cur, mut depth) = (Vec::new(), String::new(), 0);
    for c in value.chars() {
        match c {
            '(' => depth += 1,
            ')' => depth -= 1,
            ',' if depth == 0 => out.push(std::mem::take(&mut cur)),
            _ if depth == 0 => cur.push(c),
            _ => {}
        }
    }
    out.push(cur);
    out.iter().map(|p| p.split_whitespace().map(str::to_lowercase).collect::<Vec<_>>()).filter(|w| !w.is_empty()).collect()
}

/// app.js without its comments (roughly: a `//` after a space or at the start of a line starts one, so URLs stay).
fn js_code(js: &str) -> String {
    let mut out = String::new();
    let mut rest = js;
    while let Some(i) = rest.find("/*") {
        out.push_str(&rest[..i]);
        rest = rest[i + 2..].find("*/").map_or("", |j| &rest[i + 2 + j + 2..]);
    }
    out.push_str(rest);
    out.lines()
        .map(|l| match l.find("// ").filter(|&i| i == 0 || l[..i].ends_with(char::is_whitespace)) {
            Some(i) => &l[..i],
            None => l,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// "0.3s" or "300ms" in seconds.
fn secs(word: &str) -> Option<f64> {
    match word.strip_suffix("ms") {
        Some(ms) => ms.parse::<f64>().ok().map(|v| v / 1000.0),
        None => word.strip_suffix('s')?.parse().ok(),
    }
}

/// No animation repeats forever: in the main window only on the short-lived states in FOREVER_OK, in the pop-up never.
#[test]
fn no_animation_runs_forever() {
    let mut wrong = Vec::new();
    let mut used = Vec::new();
    for (page, html) in [("index.html", INDEX), ("toast.html", TOAST)] {
        for (sel, prop, value) in declarations(html) {
            if !prop.ends_with("animation") && !prop.ends_with("animation-iteration-count") {
                continue;
            }
            if !value.to_lowercase().contains("infinite") {
                continue;
            }
            for s in selectors(&sel) {
                match FOREVER_OK.iter().find(|(ok, _)| *ok == s) {
                    Some((ok, _)) if page == "index.html" => used.push(*ok),
                    _ => wrong.push(format!("{page}: {s} {{{prop}: {value}}}")),
                }
            }
        }
    }
    assert!(
        wrong.is_empty(),
        "an animation that repeats forever makes the page draw at the monitor's refresh rate while it shows; leave it \
         static, or add a short-lived state to FOREVER_OK:\n{}",
        wrong.join("\n")
    );
    // Entries no longer used come out, so the list can't quietly let one back in.
    for (ok, why) in FOREVER_OK {
        assert!(used.contains(&ok), "FOREVER_OK lists {ok} ({why}), which no longer animates forever");
    }
    // Nor from JS (an inline style, or the Web Animations API).
    let code = js_code(APP).replace(' ', "");
    assert!(!code.contains("infinite") && !code.contains("iterations:Infinity"), "app.js starts an animation that repeats forever");
}

/// The recording dot is static. It shows the whole time the buffer runs, so any animation or transition on it keeps the
/// page drawing: a smooth pulse at the monitor's refresh rate took a fifth of the GPU (v0.4.0), and even a stepped one
/// or a 10 Hz timer cost ~4.6% of a CPU core while focused, against 0.3% static (measured on the 360 Hz screen).
#[test]
fn recording_dot_has_no_css_animation_or_transition() {
    let mut wrong = Vec::new();
    for (sel, prop, value) in declarations(INDEX) {
        let moving = (prop.contains("animation") && value != "none") || prop.contains("transition");
        // The starting dot is a spinner instead (see FOREVER_OK).
        let dots = selectors(&sel).into_iter().filter(|s| s.contains("rec-dot") && s != ".rec-dot.starting").count();
        if moving && dots > 0 {
            wrong.push(format!("{sel} {{{prop}: {value}}}"));
        }
    }
    assert!(wrong.is_empty(), "the recording dot stays static:\n{}", wrong.join("\n"));
}

/// The "clip saved" pop-up is drawn over the game: it only animates while it slides in and out, a fraction of a second
/// each (v0.4.1's 3 s draining bar had it drawn at the monitor's refresh rate for its whole life).
#[test]
fn toast_only_animates_briefly() {
    let mut checked = 0;
    for (sel, prop, value) in declarations(TOAST) {
        let animation = prop.ends_with("animation") || prop.ends_with("animation-duration");
        if !animation && !prop.ends_with("transition") && !prop.ends_with("transition-duration") {
            continue;
        }
        for words in parts(&value) {
            if words == ["none"] {
                continue;
            }
            let duration = words.iter().find_map(|w| secs(w)).unwrap_or(0.0);
            assert!(duration <= 0.5, "toast.html: {sel} {{{prop}: {value}}} runs {duration} s over the game");
            if animation {
                let repeats: Vec<&String> = words.iter().filter(|w| *w == "infinite" || w.parse::<f64>().is_ok_and(|n| n != 1.0)).collect();
                assert!(repeats.is_empty(), "toast.html: {sel} {{{prop}: {value}}} repeats");
            }
            checked += 1;
        }
    }
    assert!(checked >= 2, "the slide in and out were not found ({checked})");
}

/// The pop-up window is made once and reused: rec_app::toast sets window.__TOAST for the first one and calls show()
/// for each one after. Without them, a reused pop-up would show old text.
#[test]
fn toast_page_keeps_what_the_reused_window_calls() {
    assert!(TOAST.contains("window.__TOAST") && TOAST.contains("function show("), "toast.html lost window.__TOAST or show()");
    let rec_app = include_str!("rec_app.rs");
    assert!(rec_app.contains("window.__TOAST = {data};") && rec_app.contains("show({data})"), "rec_app::toast no longer uses them");
}

/// An element has only one ::after, and a tooltip is drawn with it (`[data-tip]:hover::after`), so anything with a
/// tooltip draws its own parts with ::before. The switches drew their knob with ::after: pointing at one turned the
/// knob into a white box behind the tooltip's first word, and the rest of the text ran over the switch.
#[test]
fn nothing_with_a_tooltip_draws_its_own_after() {
    // The classes that draw an ::after: "switch" for ".switch::after", "lane-a" for ".lane-a.loading::after".
    let mut drawn = Vec::new();
    for (sel, prop, _) in declarations(INDEX) {
        for s in selectors(&sel) {
            if prop == "content" && s.ends_with("::after") && !s.contains("[data-tip]") {
                let element = s.trim_end_matches("::after").rsplit([' ', '>', '+', '~']).next().unwrap();
                let class = element.split(['.', '[', ':']).nth(1).unwrap_or_else(|| panic!("{s}: no class to look for"));
                drawn.push(class.to_string());
            }
        }
    }
    let (mut tips, mut wrong) = (0, Vec::new());
    for (page, text) in [("index.html", INDEX), ("app.js", APP)] {
        for (i, _) in text.match_indices(" data-tip") {
            let tag = text[..i].rfind('<').map_or("", |open| text[open..].split('>').next().unwrap());
            let classes = tag.split("class=\"").nth(1).map_or("", |c| c.split('"').next().unwrap());
            if classes.split_whitespace().any(|c| drawn.iter().any(|d| d == c)) {
                wrong.push(format!("{page}: {tag}>"));
            }
            tips += 1;
        }
    }
    wrong.dedup(); // a tag with both data-tip and data-tip-pos
    assert!(!drawn.is_empty() && tips > 0, "the tooltips or the ::after rules were not found ({tips}, {drawn:?})");
    assert!(
        wrong.is_empty(),
        "a tooltip is its element's ::after, and these draw a part of their own with it too; use ::before for that part:\n{}",
        wrong.join("\n")
    );
}

const NOTES: &str = include_str!("../../ui/whatsnew.js");

/// The `'…'` values given for `key` in whatsnew.js, in order (comments left out).
fn notes_values(key: &str) -> Vec<String> {
    let code = js_code(NOTES);
    let pat = format!("{key}: '");
    let mut out = Vec::new();
    let mut rest = code.as_str();
    while let Some(i) = rest.find(&pat) {
        let whole = !rest[..i].ends_with(|c: char| c.is_alphanumeric() || c == '_');
        rest = &rest[i + pat.len()..];
        let end = rest.find('\'').expect("closing quote");
        if whole {
            out.push(rest[..end].to_string());
        }
        rest = &rest[end + 1..];
    }
    out
}

/// What's new: the release notes ship in ui/whatsnew.js, newest first, and cover the version being built. The release
/// workflow sets the version before it runs the tests, so a release can't go out without its notes.
#[test]
fn release_notes_cover_this_version() {
    let versions = notes_values("version");
    let this = env!("CARGO_PKG_VERSION");
    assert!(versions.iter().any(|v| v == this), "ui/whatsnew.js has no notes for {this}: write them before releasing");
    let num = |v: &str| v.split('-').next().unwrap().split('.').map(|p| p.parse::<u64>().expect(v)).collect::<Vec<_>>();
    for w in versions.windows(2) {
        assert!(num(&w[0]) > num(&w[1]), "whatsnew.js must be newest first, once each: {} then {}", w[0], w[1]);
    }
    let dates = notes_values("date");
    assert_eq!((dates.len(), notes_values("title").len()), (versions.len(), versions.len()), "every release needs a date and a title");
    for d in dates {
        assert!(d.len() == 10 && d.chars().enumerate().all(|(i, c)| if i == 4 || i == 7 { c == '-' } else { c.is_ascii_digit() }), "date '{d}' isn't YYYY-MM-DD");
    }
    let kinds = notes_values("kind");
    assert!(!kinds.is_empty());
    for k in kinds {
        assert!(["new", "improved", "fixed"].contains(&k.as_str()), "unknown kind '{k}' in whatsnew.js");
    }
}

/// Every link in the notes ("Show me", "Try it") goes somewhere: an action the page knows, or a Settings page or
/// section it can open (app.js: wnGo, DEEP, SPAGES).
#[test]
fn release_note_links_go_somewhere() {
    let app = js_code(APP);
    let between = |a: &str, b: &str| app.split(a).nth(1).and_then(|s| s.split(b).next()).unwrap_or_else(|| panic!("{a} not in app.js")).to_string();
    let deep = format!(",{}", between("const DEEP={", "};"));
    let pages = between("const SPAGES=[", "];");
    assert!(app.contains("g==='find'"), "wnGo's actions changed");
    let links = notes_values("go");
    assert!(!links.is_empty());
    for g in links {
        let ok = match g.as_str() {
            "find" | "#settings" | "#library" => true,
            _ => g.strip_prefix("#settings-").is_some_and(|k| deep.contains(&format!(",{k}:[")) || pages.contains(&format!("'{k}'"))),
        };
        assert!(ok, "whatsnew.js links to '{g}', which the page can't open");
    }
}

/// The Support button opens the website's support page, which redirects to the current way to give. No donation
/// address is built into the app: one that changed would stay wrong in every installed copy.
#[test]
fn support_goes_through_the_website() {
    assert_eq!(crate::sys::SUPPORT_URL, "https://backtrackclips.app/support", "the bare address: no query string or tracking");
    assert!(APP.contains("BT.openSupport()") && include_str!("../../ui/bridge.js").contains("call('open_support')"));
    let files = [
        ("index.html", INDEX),
        ("app.js", APP),
        ("toast.html", TOAST),
        ("whatsnew.js", NOTES),
        ("bridge.js", include_str!("../../ui/bridge.js")),
        ("mock.js", include_str!("../../ui/mock.js")),
        ("main.rs", include_str!("main.rs")),
        ("sys.rs", include_str!("sys.rs")),
        ("rec_app.rs", include_str!("rec_app.rs")),
    ];
    for (name, text) in files {
        let text = text.to_lowercase();
        for giving in ["ko-fi.com", "github.com/sponsors", "patreon.com", "paypal.com", "paypal.me", "buymeacoffee.com"] {
            assert!(!text.contains(giving), "{name} names {giving}: link to the support page instead");
        }
    }
}

#[test]
fn css_parsing() {
    let css = "<style>/* a{animation:x 1s infinite} */ .a, .b .c{color:red;animation: spin .9s linear infinite}\
               @media (max-width:900px){.d::after{content:\"{;}\";transition:opacity .2s}}</style>";
    let d = declarations(css);
    assert_eq!(d.len(), 4, "{d:?}");
    assert_eq!(d[1], (".a, .b .c".into(), "animation".into(), "spin .9s linear infinite".into()));
    assert_eq!(d[3], (".d::after".into(), "transition".into(), "opacity .2s".into()));
    assert_eq!(selectors(".a, .b  .c"), vec![".a", ".b .c"]);
    assert_eq!(parts("in .28s cubic-bezier(.2, .8, .2, 1) forwards, out .3s ease-in 2.9s"), vec![
        vec!["in", ".28s", "cubic-bezier", "forwards"],
        vec!["out", ".3s", "ease-in", "2.9s"],
    ]);
    assert_eq!((secs(".28s"), secs("300ms"), secs("forwards")), (Some(0.28), Some(0.3), None));
}
