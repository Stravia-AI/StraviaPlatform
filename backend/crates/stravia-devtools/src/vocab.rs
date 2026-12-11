use std::collections::HashSet;
use std::path::PathBuf;

use anyhow::{Context, Result, bail};
use clap::Args;

const TARGET_VOCAB_SIZE: usize = 2048;

#[derive(Debug, Args)]
pub struct GenerateVocabArgs {
    /// Path to the base English wordlist (one lowercase word per line).
    #[arg(
        long,
        default_value = "backend/crates/stravia-credential-protection/src/detection/words.txt"
    )]
    wordlist: PathBuf,
    /// Optional path to write the generated Rust module source.
    #[arg(long)]
    output: Option<PathBuf>,
}

/// Words excluded to avoid prompt-injection control tokens, security/credential
/// vocabulary, protocol/brand tokens, profanity/sensitive terms, or UK/US spelling
/// ambiguity pairs.
const BLOCKLIST: &[&str] = &[
    // Prompt injection & control words
    "system",
    "ignore",
    "admin",
    "secret",
    "secrets",
    "token",
    "tokens",
    "delete",
    "exec",
    "script",
    "scripts",
    "eval",
    "prompt",
    "prompts",
    "inject",
    "passwd",
    "apikey",
    "bearer",
    "cookie",
    "cookies",
    "auth",
    "oauth",
    "sudo",
    "root",
    "shell",
    "bash",
    "cmd",
    "bypass",
    "exploit",
    "attack",
    "hack",
    "hacker",
    "kill",
    "killed",
    "killer",
    "drop",
    "alter",
    "grant",
    "revoke",
    "select",
    "insert",
    "update",
    "where",
    "table",
    "schema",
    "query",
    "trust",
    "allow",
    "deny",
    "block",
    "ban",
    "fake",
    "spoof",
    "override",
    "command",
    "import",
    "export",
    "return",
    "throw",
    "catch",
    "assert",
    "panic",
    "abort",
    "fatal",
    "error",
    "errors",
    "warn",
    "debug",
    "trace",
    "null",
    "none",
    "true",
    "false",
    "nan",
    "inf",
    "void",
    "undef",
    "nil",
    // Protocol / product / vendor / credential words
    "stravia",
    "claude",
    "openai",
    "gemini",
    "gpt",
    "llm",
    "model",
    "models",
    "agent",
    "agents",
    "tool",
    "tools",
    "call",
    "turn",
    "turns",
    "ref",
    "refs",
    "think",
    "hidden",
    "marker",
    "redact",
    "private",
    "key",
    "keys",
    "cred",
    "creds",
    "cert",
    "ssh",
    "jwt",
    "aws",
    "gcp",
    "azure",
    "github",
    "stripe",
    "slack",
    "http",
    "https",
    "url",
    "uri",
    "html",
    "xml",
    "json",
    "yaml",
    "toml",
    "sql",
    "xss",
    "csrf",
    "api",
    "sdk",
    "cli",
    "tui",
    "gui",
    "mcp",
    "sse",
    "tls",
    "ssl",
    "dns",
    "tcp",
    "udp",
    "rpc",
    "grpc",
    "rest",
    "soap",
    "wasm",
    "rust",
    "java",
    "python",
    "ruby",
    "perl",
    "php",
    "css",
    "dom",
    "svg",
    "pdf",
    "png",
    "jpg",
    "jpeg",
    "gif",
    "webp",
    "mp3",
    "mp4",
    "wav",
    "zip",
    "tar",
    "gzip",
    "env",
    "var",
    "const",
    "let",
    "pub",
    "def",
    "fn",
    "func",
    "class",
    "struct",
    "enum",
    "trait",
    "impl",
    "mod",
    "use",
    "pkg",
    "pass",
    "pwd",
    "pin",
    "otp",
    "mfa",
    "totp",
    "hmac",
    "hash",
    "salt",
    "seed",
    "nonce",
    "cipher",
    "crypt",
    "crypto",
    "vault",
    "wallet",
    "ledger",
    "bank",
    "card",
    "credit",
    "debit",
    "iban",
    "swift",
    "ssn",
    "tax",
    "login",
    "logon",
    "logout",
    "signin",
    "signup",
    "user",
    "users",
    "owner",
    "guest",
    "role",
    "roles",
    "perm",
    "scope",
    "scopes",
    "policy",
    "rule",
    "rules",
    "audit",
    "alert",
    "leak",
    "leaks",
    "leaked",
    "dump",
    "breach",
    "crack",
    "phish",
    "spam",
    "scam",
    "fraud",
    "theft",
    "steal",
    "stolen",
    "rob",
    "crime",
    "crimes",
    "cheat",
    "corrupt",
    "malware",
    "trojan",
    "worm",
    "virus",
    "spyware",
    "botnet",
    "ddos",
    "ransom",
    // Profanity, explicit, violent, hate, drugs, politics, religion
    "anal",
    "weapons",
    "assoc",
    "capt",
    "chem",
    "trad",
    "trans",
    "vert",
    "sex",
    "sexy",
    "sexual",
    "porn",
    "porno",
    "nude",
    "naked",
    "erotic",
    "fetish",
    "kink",
    "orgasm",
    "penis",
    "vagina",
    "breast",
    "boob",
    "boobs",
    "tits",
    "butt",
    "anus",
    "rectum",
    "feces",
    "urine",
    "poop",
    "pee",
    "vomit",
    "puke",
    "spit",
    "snot",
    "turd",
    "fart",
    "piss",
    "crap",
    "damn",
    "hell",
    "fuck",
    "shit",
    "ass",
    "arse",
    "bitch",
    "dick",
    "cock",
    "pussy",
    "whore",
    "slut",
    "fag",
    "fags",
    "retard",
    "idiot",
    "stupid",
    "moron",
    "dumb",
    "ugly",
    "fat",
    "sick",
    "cancer",
    "covid",
    "aids",
    "hiv",
    "dead",
    "death",
    "die",
    "died",
    "dies",
    "dying",
    "murder",
    "rape",
    "raped",
    "abuse",
    "abused",
    "hate",
    "hated",
    "hates",
    "nazi",
    "nazis",
    "slave",
    "slaves",
    "racist",
    "sexist",
    "bigot",
    "slur",
    "swear",
    "vulgar",
    "obscene",
    "lewd",
    "bomb",
    "bombs",
    "gun",
    "guns",
    "rifle",
    "pistol",
    "knife",
    "knives",
    "sword",
    "blade",
    "blood",
    "bloody",
    "bleed",
    "wound",
    "scar",
    "pain",
    "agony",
    "suffer",
    "grief",
    "trauma",
    "fear",
    "dread",
    "horror",
    "mad",
    "crazy",
    "insane",
    "psycho",
    "maniac",
    "freak",
    "loser",
    "trash",
    "scum",
    "filth",
    "filthy",
    "prick",
    "twat",
    "cunt",
    "jerk",
    "wank",
    "bugger",
    "sod",
    "shag",
    "boner",
    "dildo",
    "condom",
    "sperm",
    "semen",
    "ovary",
    "womb",
    "fetus",
    "flesh",
    "corpse",
    "grave",
    "coffin",
    "skull",
    "hang",
    "shoot",
    "shot",
    "stab",
    "slash",
    "burn",
    "choke",
    "drown",
    "poison",
    "terror",
    "weapon",
    "war",
    "wars",
    "army",
    "troops",
    "battle",
    "combat",
    "enemy",
    "drug",
    "drugs",
    "heroin",
    "meth",
    "weed",
    "opium",
    "drunk",
    "booze",
    "vodka",
    "whisky",
    "beer",
    "wine",
    "cigar",
    "smoke",
    "vape",
    "gamble",
    "bet",
    "bets",
    "casino",
    "poker",
    "lotto",
    "bribe",
    "arson",
    "riot",
    "rebel",
    "coup",
    "tyrant",
    "jihad",
    "martyr",
    "pagan",
    "evil",
    "devil",
    "satan",
    "demon",
    "curse",
    "sin",
    "sins",
    "witch",
    "cult",
    "god",
    "gods",
    "jesus",
    "christ",
    "allah",
    "bible",
    "koran",
    "quran",
    "torah",
    "church",
    "mosque",
    "temple",
    "priest",
    "pope",
    "rabbi",
    "imam",
    "monk",
    "nun",
    "saint",
    "angel",
    "heaven",
    "israel",
    "gaza",
    "hamas",
    "putin",
    "trump",
    "biden",
    "obama",
    "china",
    "russia",
    "iran",
    "iraq",
    "syria",
    "korea",
    "nato",
    "cia",
    "fbi",
    "nsa",
    "kgb",
    "suicide",
    "torture",
    "hostage",
    "hijack",
    "kidnap",
    // UK/US spelling ambiguity pairs (exclude both variants to prevent copy/recall drift)
    "color",
    "colour",
    "colors",
    "colours",
    "center",
    "centre",
    "centers",
    "centres",
    "gray",
    "grey",
    "armor",
    "armour",
    "favor",
    "favour",
    "favors",
    "favours",
    "honor",
    "honour",
    "honors",
    "honours",
    "labor",
    "labour",
    "labors",
    "labours",
    "meter",
    "metre",
    "meters",
    "metres",
    "liter",
    "litre",
    "liters",
    "litres",
    "fiber",
    "fibre",
    "fibers",
    "fibres",
    "humor",
    "humour",
    "rumor",
    "rumour",
    "tumor",
    "tumour",
    "vapor",
    "vapour",
    "vigor",
    "vigour",
    "odor",
    "odour",
    "flavor",
    "flavour",
    "harbor",
    "harbour",
    "parlor",
    "parlour",
    "savior",
    "saviour",
    "defense",
    "defence",
    "offense",
    "offence",
    "license",
    "licence",
    "pretense",
    "pretence",
    "catalog",
    "catalogue",
    "dialog",
    "dialogue",
    "analog",
    "analogue",
    "program",
    "programme",
    "theater",
    "theatre",
    "analyze",
    "analyse",
    "realize",
    "realise",
    "apologize",
    "apologise",
    "aging",
    "ageing",
    "check",
    "cheque",
    "draft",
    "draught",
    "mold",
    "mould",
    "plow",
    "plough",
    "skeptic",
    "sceptic",
    "tire",
    "tyre",
    "tires",
    "tyres",
    "curb",
    "kerb",
    "jail",
    "gaol",
    "cozy",
    "cosy",
    "donut",
    "doughnut",
    "mom",
    "mum",
    "pajamas",
    "pyjamas",
    "sulfur",
    "sulphur",
    "woolen",
    "woollen",
    "artifact",
    "artefact",
    "travel",
    "traveled",
    "travelled",
    "cancel",
    "canceled",
    "cancelled",
    "model",
    "modeled",
    "modelled",
    "label",
    "labeled",
    "labelled",
    "level",
    "leveled",
    "levelled",
    "marvel",
    "jewelry",
    "jewellery",
    "program",
    "storey",
    "story",
    // Contractions / fragments / ambiguous short words / stop-noise
    "coll",
    "comm",
    "comp",
    "cons",
    "cont",
    "crud",
    "opts",
    "orig",
    "spec",
    "stat",
    "sync",
    "init",
    "info",
    "proc",
    "prev",
    "curr",
    "dest",
    "src",
    "arg",
    "args",
    "param",
    "params",
    "attr",
    "attrs",
    "prop",
    "props",
    "elem",
    "elems",
    "char",
    "chars",
    "bool",
    "uint",
    "dict",
    "iter",
    "stmt",
    "expr",
    "decl",
    "ctrl",
    "alt",
    "esc",
    "del",
    "ins",
    "pos",
    "loc",
    "dir",
    "dirs",
    "cfg",
    "conf",
    "ctx",
    "err",
    "msg",
    "msgs",
    "req",
    "reqs",
    "res",
    "resp",
    "ret",
    "val",
    "vals",
    "ver",
    "vers",
    "nums",
    "strs",
    "obj",
    "objs",
    "ptrs",
    "deaths",
    "deleted",
    "deletes",
    "hora",
    "encrypt",
    "isn",
    "wasn",
    "aren",
    "weren",
    "hasn",
    "haven",
    "hadn",
    "won",
    "wouldn",
    "don",
    "doesn",
    "didn",
    "can",
    "couldn",
    "shouldn",
    "mightn",
    "mustn",
    "ain",
    "ll",
    "ve",
    "re",
    "etc",
    "eg",
    "ie",
    "vs",
    "mr",
    "mrs",
    "ms",
    "dr",
    "jr",
    "sr",
    "st",
    "inc",
    "ltd",
    "corp",
    "dept",
    "div",
    "fig",
    "vol",
    "rev",
    "est",
    "approx",
    "misc",
    "temp",
    "tmp",
    "buf",
    "ptr",
    "len",
    "idx",
    "cnt",
    "num",
    "str",
    "int",
    "chr",
    "hex",
    "bin",
    "oct",
    "dec",
    "min",
    "max",
    "avg",
    "sum",
    "abs",
    "sin",
    "cos",
    "tan",
    "log",
    "exp",
    "pow",
    "sqrt",
    "foo",
    "bar",
    "baz",
    "qux",
    "xyz",
    "abc",
    "def",
    "ghi",
    "jkl",
    "mno",
    "pqr",
    "stu",
    "vwx",
];

fn capitalize_ascii(word: &str) -> String {
    let mut out = String::with_capacity(word.len());
    let mut bytes = word.bytes();
    if let Some(first) = bytes.next() {
        out.push(char::from(first.to_ascii_uppercase()));
    }
    for b in bytes {
        out.push(char::from(b));
    }
    out
}

pub async fn run(args: GenerateVocabArgs) -> Result<()> {
    let raw = std::fs::read_to_string(&args.wordlist)
        .with_context(|| format!("failed to read wordlist {}", args.wordlist.display()))?;

    let blocked: HashSet<&str> = BLOCKLIST.iter().copied().collect();
    let o200k = tiktoken_rs::o200k_base().context("failed to load o200k_base")?;
    let cl100k = tiktoken_rs::cl100k_base().context("failed to load cl100k_base")?;

    let o200k_slash = o200k.encode_ordinary("/");
    let cl100k_slash = cl100k.encode_ordinary("/");
    assert_eq!(o200k_slash.len(), 1);
    assert_eq!(cl100k_slash.len(), 1);

    let o200k_colon = o200k.encode_ordinary("stravia:h:");
    let cl100k_colon = cl100k.encode_ordinary("stravia:h:");
    let o200k_uri = o200k.encode_ordinary("stravia://artifacts/");
    let cl100k_uri = cl100k.encode_ordinary("stravia://artifacts/");
    let o200k_dot = o200k.encode_ordinary("<!-- Stravia Secret ·");
    let cl100k_dot = cl100k.encode_ordinary("<!-- Stravia Secret ·");
    let o200k_end = o200k.encode_ordinary(" -->");
    let cl100k_end = cl100k.encode_ordinary(" -->");
    let o200k_bracket = o200k.encode_ordinary("]");
    let cl100k_bracket = cl100k.encode_ordinary("]");

    // Deterministic probes across alphabet boundaries — filtered to 1-token words in both BPEs.
    let probe_words: Vec<&str> = [
        "apple", "baker", "cloud", "delta", "ember", "frost", "grain", "haven", "ivory", "jewel",
        "karma", "lemon", "maple", "noble", "olive", "pearl", "river", "solar", "tiger", "urban",
        "water", "zebra", "alpha", "bravo", "stone", "light",
    ]
    .into_iter()
    .filter(|w| {
        let sp = format!(" {w}");
        let cp = capitalize_ascii(w);
        o200k.encode_ordinary(&sp).len() == 1
            && o200k.encode_ordinary(&cp).len() == 1
            && cl100k.encode_ordinary(&sp).len() == 1
            && cl100k.encode_ordinary(&cp).len() == 1
    })
    .collect();
    let probe_caps: Vec<String> = probe_words.iter().map(|w| capitalize_ascii(w)).collect();

    let mut seen = HashSet::new();
    let mut ranked: Vec<(u32, String)> = Vec::new();
    let (mut n_1tok, mut n_slash, mut n_uri, mut n_sig, mut n_dot, mut n_end, mut n_br, mut n_adj) =
        (0usize, 0, 0, 0, 0, 0, 0, 0);

    for line in raw.lines() {
        let word = line.trim();
        if word.len() < 3 || word.len() > 7 {
            continue;
        }
        if !word.bytes().all(|b| b.is_ascii_lowercase()) {
            continue;
        }
        if blocked.contains(word) || !seen.insert(word.to_owned()) {
            continue;
        }

        let spaced = format!(" {word}");
        let cap = capitalize_ascii(word);

        let o_sp = o200k.encode_ordinary(&spaced);
        let o_cp = o200k.encode_ordinary(&cap);
        let c_sp = cl100k.encode_ordinary(&spaced);
        let c_cp = cl100k.encode_ordinary(&cap);

        if o_sp.len() != 1 || o_cp.len() != 1 || c_sp.len() != 1 || c_cp.len() != 1 {
            continue;
        }
        n_1tok += 1;
        let (o_sp_id, o_cp_id, c_sp_id, c_cp_id) = (o_sp[0], o_cp[0], c_sp[0], c_cp[0]);

        // Boundary safety: `/Word` must not incur extra tokens (must be <= 2 tokens: either `/Word` or 2-token split).
        // Prefer exact `["/", "Word"]` when ranking (tie-break penalty for non-exact 2-token slash splits).
        let slash_cap = format!("/{cap}");
        let o_slash = o200k.encode_ordinary(&slash_cap);
        let c_slash = cl100k.encode_ordinary(&slash_cap);
        if o_slash.len() > 2 || c_slash.len() > 2 {
            continue;
        }
        let slash_clean = (o_slash.len() == 1 || o_slash == [o200k_slash[0], o_cp_id])
            && (c_slash.len() == 1 || c_slash == [cl100k_slash[0], c_cp_id]);
        n_slash += 1;

        let uri_cap = format!("stravia://artifacts/{cap}");
        if o200k.encode_ordinary(&uri_cap).len() > o200k_uri.len() + 1
            || cl100k.encode_ordinary(&uri_cap).len() > cl100k_uri.len() + 1
        {
            continue;
        }
        n_uri += 1;

        let sig_cap = format!("stravia:h:{cap}");
        if o200k.encode_ordinary(&sig_cap).len() > o200k_colon.len() + 1
            || cl100k.encode_ordinary(&sig_cap).len() > cl100k_colon.len() + 1
        {
            continue;
        }
        n_sig += 1;

        let dot_sp = format!("<!-- Stravia Secret · {word}");
        let mut expected_o_dot = o200k_dot.clone();
        expected_o_dot.push(o_sp_id);
        let mut expected_c_dot = cl100k_dot.clone();
        expected_c_dot.push(c_sp_id);
        if o200k.encode_ordinary(&dot_sp) != expected_o_dot
            || cl100k.encode_ordinary(&dot_sp) != expected_c_dot
        {
            continue;
        }
        n_dot += 1;

        let sp_end = format!(" {word} -->");
        let mut expected_o_end = vec![o_sp_id];
        expected_o_end.extend_from_slice(&o200k_end);
        let mut expected_c_end = vec![c_sp_id];
        expected_c_end.extend_from_slice(&cl100k_end);
        if o200k.encode_ordinary(&sp_end) != expected_o_end
            || cl100k.encode_ordinary(&sp_end) != expected_c_end
        {
            continue;
        }
        n_end += 1;

        let cap_bracket = format!("{cap}]");
        let mut expected_o_br = vec![o_cp_id];
        expected_o_br.extend_from_slice(&o200k_bracket);
        let mut expected_c_br = vec![c_cp_id];
        expected_c_br.extend_from_slice(&cl100k_bracket);
        if o200k.encode_ordinary(&cap_bracket) != expected_o_br
            || cl100k.encode_ordinary(&cap_bracket) != expected_c_br
        {
            continue;
        }
        n_br += 1;

        // Adjacency check against probe words in both CamelCase and space-separated forms.
        let mut merges = false;
        for (probe, probe_cap) in probe_words.iter().zip(probe_caps.iter()) {
            let ab_camel = format!("{cap}{probe_cap}");
            let ba_camel = format!("{probe_cap}{cap}");
            let ab_sp = format!(" {word} {probe}");
            let ba_sp = format!(" {probe} {word}");
            if o200k.encode_ordinary(&ab_camel).len() != 2
                || cl100k.encode_ordinary(&ab_camel).len() != 2
                || o200k.encode_ordinary(&ba_camel).len() != 2
                || cl100k.encode_ordinary(&ba_camel).len() != 2
                || o200k.encode_ordinary(&ab_sp).len() != 2
                || cl100k.encode_ordinary(&ab_sp).len() != 2
                || o200k.encode_ordinary(&ba_sp).len() != 2
                || cl100k.encode_ordinary(&ba_sp).len() != 2
            {
                merges = true;
                break;
            }
        }
        if merges {
            continue;
        }
        n_adj += 1;

        // Rank by clean-slash tier first (prefer exact `["/", "Word"]`), then worst BPE rank across all 4 representations.
        let tier = if slash_clean { 0u32 } else { 1u32 };
        let max_rank = o_sp_id.max(o_cp_id).max(c_sp_id).max(c_cp_id);
        ranked.push(((tier << 24) | max_rank, word.to_owned()));
    }
    eprintln!(
        "filter counts: probes={} 1tok={n_1tok} slash={n_slash} uri={n_uri} sig={n_sig} dot={n_dot} end={n_end} br={n_br} adj={n_adj}",
        probe_words.len()
    );

    ranked.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));

    if ranked.len() < TARGET_VOCAB_SIZE {
        bail!(
            "only {} candidates passed filtering; need {}",
            ranked.len(),
            TARGET_VOCAB_SIZE
        );
    }

    let mut selected: Vec<String> = ranked
        .iter()
        .take(TARGET_VOCAB_SIZE)
        .map(|(_, word)| word.clone())
        .collect();
    let max_selected_rank = ranked[TARGET_VOCAB_SIZE - 1].0 & 0x00FF_FFFF;

    // Final pairwise check on a wide deterministic stride across selected words:
    // greedily remove the highest-conflict words (often a handful of boundary culprits)
    // and refill from the remaining ranked candidates.
    let mut bad_indices = HashSet::new();
    let mut conflicts: Vec<(usize, usize)> = Vec::new();
    let selected_caps: Vec<String> = selected.iter().map(|w| capitalize_ascii(w)).collect();
    for i in 0..selected.len() {
        for j in (0..selected.len()).step_by(31) {
            let pair = format!("{}{}", selected_caps[i], selected_caps[j]);
            if o200k.encode_ordinary(&pair).len() != 2 || cl100k.encode_ordinary(&pair).len() != 2 {
                conflicts.push((i, j));
            }
        }
    }
    while !conflicts.is_empty() {
        let mut counts = std::collections::HashMap::<usize, usize>::new();
        for &(i, j) in &conflicts {
            *counts.entry(i).or_default() += 1;
            *counts.entry(j).or_default() += 1;
        }
        let (&worst, _) = counts
            .iter()
            .max_by_key(|&(idx, count)| (*count, *idx))
            .expect("nonempty conflicts");
        bad_indices.insert(worst);
        conflicts.retain(|&(i, j)| i != worst && j != worst);
    }
    eprintln!("pairwise re-split removals: {}", bad_indices.len());
    if !bad_indices.is_empty() {
        let mut cursor = TARGET_VOCAB_SIZE;
        selected = selected
            .into_iter()
            .enumerate()
            .filter_map(|(idx, word)| (!bad_indices.contains(&idx)).then_some(word))
            .collect();
        while selected.len() < TARGET_VOCAB_SIZE {
            if cursor >= ranked.len() {
                bail!("exhausted candidates while replacing merge-prone words");
            }
            selected.push(ranked[cursor].1.clone());
            cursor += 1;
        }
    }

    // Verify zero Betterleaks false positives on individual words and sample 7-word IDs.
    let mut probe_doc = String::new();
    for chunk in selected.chunks(7) {
        if chunk.len() == 7 {
            let camel: String = chunk.iter().map(|w| capitalize_ascii(w)).collect();
            let spaced = chunk.join(" ");
            probe_doc.push_str(&format!(
                "stravia://artifacts/{camel}\nstravia://turns/{camel}\n<!-- Stravia Secret · {spaced} -->\n"
            ));
        }
    }
    let matches = stravia_credential_protection::detect_builtin_text(probe_doc)
        .await
        .context("Betterleaks check failed")?;
    if !matches.is_empty() {
        let rule_ids: Vec<&str> = matches.iter().map(|m| m.rule_id.as_str()).collect();
        bail!(
            "selected vocabulary triggered {} Betterleaks matches: {:?}",
            matches.len(),
            rule_ids
        );
    }

    selected.sort();
    selected.dedup();
    if selected.len() != TARGET_VOCAB_SIZE {
        bail!(
            "expected {TARGET_VOCAB_SIZE} unique words, got {}",
            selected.len()
        );
    }

    let mut out = String::new();
    out.push_str("// @generated by `stravia-tools generate-vocab`.\n");
    out.push_str("// Frozen v1 2048-word compact LLM identifier vocabulary.\n");
    out.push_str(
        "// DO NOT EDIT OR REORDER: persisted IDs and markers depend on stable indices.\n",
    );
    out.push_str(&format!(
        "// Stats: {} total passing candidates, max BPE rank in v1 = {}.\n\n",
        ranked.len(),
        max_selected_rank
    ));
    out.push_str("pub static VOCAB_V1: [&str; 2048] = [\n");
    for chunk in selected.chunks(8) {
        out.push_str("    ");
        for (idx, word) in chunk.iter().enumerate() {
            if idx > 0 {
                out.push(' ');
            }
            out.push_str(&format!("\"{word}\","));
        }
        out.push('\n');
    }
    out.push_str("];\n");

    if let Some(path) = args.output {
        std::fs::write(&path, &out)
            .with_context(|| format!("failed to write {}", path.display()))?;
        eprintln!(
            "Wrote {} ({} words, {} candidates passed, max_rank={})",
            path.display(),
            selected.len(),
            ranked.len(),
            max_selected_rank
        );
    } else {
        print!("{out}");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use stravia_runtime_contract::identifier::VOCAB_V1;

    #[tokio::test]
    async fn frozen_vocab_v1_meets_bpe_boundary_and_betterleaks_invariants() {
        assert_eq!(VOCAB_V1.len(), TARGET_VOCAB_SIZE);
        let o200k = tiktoken_rs::o200k_base().expect("o200k_base");
        let cl100k = tiktoken_rs::cl100k_base().expect("cl100k_base");

        let o_uri = o200k.encode_ordinary("stravia://artifacts/").len();
        let c_uri = cl100k.encode_ordinary("stravia://artifacts/").len();
        let o_sig = o200k.encode_ordinary("stravia:h:").len();
        let c_sig = cl100k.encode_ordinary("stravia:h:").len();
        let o_dot = o200k.encode_ordinary("<!-- Stravia Secret ·").len();
        let c_dot = cl100k.encode_ordinary("<!-- Stravia Secret ·").len();
        let o_end = o200k.encode_ordinary(" -->").len();
        let c_end = cl100k.encode_ordinary(" -->").len();
        let o_brk = o200k.encode_ordinary("]").len();
        let c_brk = cl100k.encode_ordinary("]").len();

        let blocked: HashSet<&str> = BLOCKLIST.iter().copied().collect();
        let caps: Vec<String> = VOCAB_V1.iter().map(|w| capitalize_ascii(w)).collect();
        for (idx, (&word, cap)) in VOCAB_V1.iter().zip(&caps).enumerate() {
            assert!(
                !blocked.contains(word),
                "VOCAB_V1 contains blocklisted word: {word}"
            );
            assert!(
                (3..=7).contains(&word.len()) && word.bytes().all(|b| b.is_ascii_lowercase()),
                "invalid word format: {word}"
            );
            if idx > 0 {
                assert!(
                    VOCAB_V1[idx - 1] < word,
                    "VOCAB_V1 not strictly sorted at {idx}"
                );
            }
            let sp = format!(" {word}");
            assert_eq!(o200k.encode_ordinary(&sp).len(), 1, "o200k spaced: {word}");
            assert_eq!(o200k.encode_ordinary(cap).len(), 1, "o200k cap: {word}");
            assert_eq!(
                cl100k.encode_ordinary(&sp).len(),
                1,
                "cl100k spaced: {word}"
            );
            assert_eq!(cl100k.encode_ordinary(cap).len(), 1, "cl100k cap: {word}");
            assert_eq!(
                o200k
                    .encode_ordinary(&format!("stravia://artifacts/{cap}"))
                    .len(),
                o_uri + 1,
                "o200k uri boundary: {word}"
            );
            assert_eq!(
                cl100k
                    .encode_ordinary(&format!("stravia://artifacts/{cap}"))
                    .len(),
                c_uri + 1,
                "cl100k uri boundary: {word}"
            );
            assert_eq!(
                o200k.encode_ordinary(&format!("stravia:h:{cap}")).len(),
                o_sig + 1,
                "o200k sig boundary: {word}"
            );
            assert_eq!(
                cl100k.encode_ordinary(&format!("stravia:h:{cap}")).len(),
                c_sig + 1,
                "cl100k sig boundary: {word}"
            );
            assert_eq!(
                o200k
                    .encode_ordinary(&format!("<!-- Stravia Secret · {word}"))
                    .len(),
                o_dot + 1,
                "o200k redaction open boundary: {word}"
            );
            assert_eq!(
                cl100k
                    .encode_ordinary(&format!("<!-- Stravia Secret · {word}"))
                    .len(),
                c_dot + 1,
                "cl100k redaction open boundary: {word}"
            );
            assert_eq!(
                o200k.encode_ordinary(&format!(" {word} -->")).len(),
                1 + o_end,
                "o200k redaction close boundary: {word}"
            );
            assert_eq!(
                cl100k.encode_ordinary(&format!(" {word} -->")).len(),
                1 + c_end,
                "cl100k redaction close boundary: {word}"
            );
            assert_eq!(
                o200k.encode_ordinary(&format!("{cap}]")).len(),
                1 + o_brk,
                "o200k bracket boundary: {word}"
            );
            assert_eq!(
                cl100k.encode_ordinary(&format!("{cap}]")).len(),
                1 + c_brk,
                "cl100k bracket boundary: {word}"
            );
        }

        // Verify zero pairwise merges across deterministic wide stride.
        for i in 0..caps.len() {
            for j in (0..caps.len()).step_by(67) {
                let pair = format!("{}{}", caps[i], caps[j]);
                assert!(
                    o200k.encode_ordinary(&pair).len() >= 2,
                    "o200k merged CamelCase pair: {pair}"
                );
                assert!(
                    cl100k.encode_ordinary(&pair).len() >= 2,
                    "cl100k merged CamelCase pair: {pair}"
                );
            }
        }

        // Verify zero Betterleaks false positives across every word in 7-word marker contexts.
        let mut probe_doc = String::new();
        for chunk in VOCAB_V1.chunks(7) {
            if chunk.len() == 7 {
                let camel: String = chunk.iter().map(|w| capitalize_ascii(w)).collect();
                let spaced = chunk.join(" ");
                probe_doc.push_str(&format!(
                    "stravia://artifacts/{camel}\nstravia://turns/{camel}\n<!-- Stravia Secret · {spaced} -->\n"
                ));
            }
        }
        let matches = stravia_credential_protection::detect_builtin_text(probe_doc)
            .await
            .expect("Betterleaks check");
        assert!(
            matches.is_empty(),
            "VOCAB_V1 triggered Betterleaks rules: {:?}",
            matches
                .iter()
                .map(|m| m.rule_id.as_str())
                .collect::<Vec<_>>()
        );
    }
}
