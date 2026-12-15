const R = window.REWIND,
  C = R.full.cases,
  $ = (id) => document.getElementById(id);
const canvas = document.querySelector("canvas"),
  g = canvas.getContext("2d");
const seq = [
  0, 5.5, 8.8, 16.25, 22.5, 30.95, 36.95, 43.3, 50.65, 55.55, 61.65, 69, 76.5,
];
const chapters = [
  "Incident",
  "Snapshot",
  "Savant",
  "Output",
  "Findings",
  "Scorecard",
  "Verify",
];
const stops = [0, 2, 4, 6, 7, 10, 12];
const fmt = (n) => n.toLocaleString("en-US");
const safe = (s) =>
  String(s).replace(/[&<>"']/g, (x) => "&#" + x.charCodeAt(0) + ";");
const clamp = (x) => Math.max(0, Math.min(1, x));
const smooth = (x) => clamp(x) ** 2 * (3 - 2 * clamp(x));
const gold = "#ff9358",
  silver = "#bbc4d2",
  ink = "#11151a",
  mint = "#9df2d3";
const files = R.tree.map(([path, bytes], i) => ({
  path,
  bytes,
  i,
  angle: i * 2.39996,
  d: Math.sqrt((i + 1) / R.tree.length),
  z: Math.sin(i * 193.7),
}));
function draw(t, stage, p) {
  const bg = g.createRadialGradient(1170, 436, 10, 1170, 436, 557);
  bg.addColorStop(0, "#60332249");
  bg.addColorStop(0.66, "#431a0c27");
  bg.addColorStop(1, "#06080b00");
  g.clearRect(0, 0, 1600, 900);
  if (stage >= 6 && stage < 12) return;
  g.fillStyle = bg;
  g.fillRect(0, 0, 1600, 900);
  g.save();
  g.translate(1170, 440);
  const gathered =
    stage === 4 ? smooth(p / 3.5) : stage === 5 ? 1 - smooth(p / 2) : 0;
  const size = stage === 1 ? 1 - 0.17 * Math.sin(p) : 1;
  g.scale(size, size);
  const tick = t * 0.074;
  for (let i = 0; i < 4; i++) {
    g.beginPath();
    g.ellipse(0, 0, 320 + i * 13, 320 + i * 13, 0, 0, Math.PI * 2);
    g.strokeStyle = i === 1 ? "#ffffff19" : "#ffffff08";
    g.stroke();
  }
  for (let i = 0; i < 120; i++) {
    g.rotate(Math.PI / 60);
    g.fillStyle = i % 5 ? "#81889466" : "#aab0bbaf";
    g.fillRect(336, -0.6, i % 5 ? 3 : 10, 1.2);
  }
  const pts = files.map((f) => {
    let a = f.angle + tick * (1 + f.d / 3);
    let r = 82 + 232 * f.d;
    let x = r * Math.cos(a),
      y = r * Math.sin(a),
      z = 75 * f.z;
    const turn = 0.7 + 0.28 * Math.sin(t * 0.48);
    let v = y * Math.cos(turn) - z * Math.sin(turn),
      depth = (y * Math.sin(turn) + z * Math.cos(turn)) / 380;
    const lens = 1 + 0.21 * depth;
    let xx = (x * 0.933 + v * 0.36) * lens,
      yy = (v * 0.933 - x * 0.36) * lens;
    let mix = stage === 2 ? smooth(p / 2) * (1 - smooth((p - 4.9) / 1.7)) : 0;
    xx = xx * (1 - mix) + ((f.i % 22) - 10.5) * 25 * mix;
    yy = yy * (1 - mix) + (Math.floor(f.i / 22) - 9.5) * 24 * mix;
    const factor = 1 - 0.55 * gathered * clamp(1.15 + 0.15 * Math.sin(f.i));
    return { ...f, x: xx * factor, y: yy * factor, depth };
  });
  const selected = pts.filter((f) => C.some((c) => c.file === f.path));
  g.lineWidth = 1;
  for (const a of pts) {
    let b = pts[(a.i + 34) % pts.length];
    if (Math.hypot(a.x - b.x, a.y - b.y) < 124) {
      g.beginPath();
      g.moveTo(a.x, a.y);
      g.lineTo(b.x, b.y);
      g.strokeStyle = "rgba(198,207,221," + (0.09 + 0.07 * a.depth) + ")";
      g.stroke();
    }
  }
  for (const a of pts) {
    const important = selected.includes(a);
    let w =
      (1.5 + Math.sqrt(a.bytes / 13500)) * Math.max(0.45, 1 + a.depth * 0.6);
    const hot =
      stage === 5
        ? short.included.includes(a.path)
        : important || Math.sin(1.4 * t - a.d * 4 + 0.22 * a.z) > 0.88;
    g.globalAlpha = hot ? 1 : stage === 5 ? 0.12 : clamp(0.57 + a.depth * 0.55);
    g.fillStyle = hot ? gold : silver;
    if (hot) {
      g.shadowColor = gold;
      g.shadowBlur = 10;
    }
    g.fillRect(a.x - w * 0.5, a.y - w * 0.5, w, w);
    g.shadowBlur = 0;
  }
  g.globalAlpha = 1;
  if (stage !== 2 || p < 0.4 || p > 6.45) {
    const phase = stage === 0 || stage === 1;
    const label = phase
      ? "0.7.7"
      : stage === 5
        ? String(short.files)
        : stage >= 5
          ? "SAVANT"
          : "431";
    g.fillStyle = "#0c0c0eee";
    g.beginPath();
    g.arc(0, 0, 67, 0, Math.PI * 2);
    g.fill();
    g.strokeStyle = "#ed996064";
    g.stroke();
    g.textAlign = "center";
    g.fillStyle = "#fff3df";
    g.font = "bold 28px Arial";
    g.fillText(label, 0, 4);
    g.fillStyle = gold;
    g.font = "13px Consolas";
    g.fillText(
      phase
        ? "SNAPSHOT"
        : stage === 5
          ? "FILES"
          : stage >= 5
            ? "1.4"
            : "RS FILES",
      0,
      27,
    );
  }
  g.restore();
}
const base = "https://github.com/talmetis-labs/aizen";
const short = R.short,
  full = R.full,
  hits = (x) => x.cases.filter((c) => c.matched).length;
const fileLink = (f, lines = []) =>
  base +
  "/blob/" +
  full.rev +
  "/" +
  f.split("/").map(encodeURIComponent).join("/") +
  (lines.length === 1 ? "#L" + lines[0] : "");
const pad = (n) => String(n).padStart(2, "0");
const tag = (t) => '<div class="tag">' + t + "</div>";
const column = (t, title, detail, cmd = "") =>
  '<div class="col">' +
  tag(t) +
  "<h1>" +
  title +
  "</h1><p>" +
  detail +
  "</p>" +
  (cmd ? '<code class="cmd">' + cmd + "</code>" : "") +
  "</div>";
const fact = (k, v) =>
  '<div><div class="micro">' +
  k +
  '</div><div class="big">' +
  v +
  "</div></div>";
const view = (i) => {
  if (i === 0)
    return column(
      "A real bug in Aizen Core",
      "“Open YouTube.”<br><em>Why did it build?</em>",
      "The browser opened. Then my coding agent ran a Rust build. No code had changed.",
      '<span class="accent">→</span> cargo build --tests',
    );
  if (i === 1)
    return column(
      "Aizen Rewind",
      "Could it find<br>its <em>own bug?</em>",
      "We have the fix. The model doesn’t.",
    );
  if (i === 2)
    return (
      '<div class="col">' +
      tag("Git snapshot  /  30 Nov 2026") +
      "<h1>Five bugs.<br><em>One time capsule.</em></h1>" +
      C.map(
        (c) =>
          '<div class="row"><span class="accent">' +
          c.id +
          "</span>" +
          safe(c.title) +
          "</div>",
      ).join("") +
      "</div>"
    );
  if (i === 3)
    return column(
      "Input  /  Git archive",
      "<em>" + fmt(full.files) + "</em> Rust files.<br>Zero future diffs.",
      "Every Rust file under src/ in Core 0.7.7, plus five reports. No release notes or later commits.",
      '<a href="' +
        base +
        "/tree/" +
        full.rev +
        '/src" target="_blank" rel="noopener">ea43473 &nbsp; / &nbsp; src/**/*.rs &nbsp; ↗</a>',
    );
  if (i === 4)
    return column(
      "Aizen CLI 0.7.13  /  SubQ API",
      "<em>" + fmt(full.usage.prompt_tokens) + "</em><br>input tokens.",
      "One call to SubQ Savant 1.4. Five predictions in a single response.",
      '<span class="accent">$</span> aizen chat -m subq-savant-1.4<br><span class="dim">HTTP 200 &nbsp;·&nbsp; ' +
        full.seconds.toFixed(1) +
        "s elapsed &nbsp;·&nbsp; time compressed</span>",
    );
  if (i === 5)
    return column(
      "Control  /  BM25 retrieval",
      "Same model.<br><em>Less context.</em>",
      fmt(short.usage.prompt_tokens) +
        " input tokens. The same five reports, with code excerpts ranked by keyword relevance.",
      '<span class="accent">' +
        short.parts +
        '</span> excerpts &nbsp; / &nbsp; <span class="accent">' +
        short.files +
        "</span> files &nbsp; / &nbsp; 1 call",
    );
  if (i === 6)
    return '<div class="full"><div class="top"><h2>What Savant <i>returned.</i></h2><a class="micro" href="./evidence/full.jsonl" target="_blank" rel="noopener">OPEN TRACE ↗</a></div><div class="panel"><div class="top" style="margin:0 0 1.3vw"><code><span class="yes">✓ 200</span> &nbsp; POST /v1/chat/completions</code><span class="micro" id="stamp"></span></div><code style="height:17.112vw;white-space:pre-wrap;overflow:hidden;line-height:1.55;overflow-wrap:anywhere;color:#ffc495;font-size:1.38vw" id="deltas"></code></div><div class="footnote">Response replay · Content deltas only · Reasoning excluded</div></div>';
  if (i >= 7 && i <= 9) return showCase([0, 1, 2][i - 7]);
  if (i === 11) {
    return (
      '<div class="full">' +
      tag("Stricter test  /  Unique source quote in a diff hunk") +
      '<div class="top"><h2>How close to the <i>patch?</i></h2><span class="micro">GIT DIFF &nbsp; · &nbsp; ± 3 LINES</span></div><div class="metrics">' +
      [short, full]
        .map(
          (run, n) =>
            '<div><span class="micro">' +
            (n ? "FULL CONTEXT" : "BM25 EXCERPTS") +
            '</span><div class="big ' +
            (n ? "yes" : "dim") +
            '">' +
            run.cases.filter((c) => c.overlap).length +
            '<span style="font-size:.5em"> / 5</span></div><div class="rail">' +
            run.cases
              .map(
                (c) =>
                  '<span class="tick ' +
                  (c.overlap ? "in" : "") +
                  '">' +
                  c.id +
                  "</span>",
              )
              .join("") +
            "</div></div>",
        )
        .join("") +
      '</div><div class="footnote">Each marker represents a report. Highlighted quotes appear inside a later Git hunk.</div></div>'
    );
  }
  if (i === 10) {
    return (
      '<div class="full">' +
      tag("Historical replay   /   first-choice file matches") +
      '<div class="top"><h2>What did it <i>find?</i></h2><h3><span class="dim">BM25 &nbsp; ' +
      hits(short) +
      '/5</span> &nbsp; &nbsp; <span class="yes">Full context &nbsp; ' +
      hits(full) +
      '/5</span></h3></div><div class="scoreline head"><span>Report</span><span>Target file</span><span>BM25</span><span>Full src/</span></div>' +
      C.map(
        (c, n) =>
          '<button class="scoreline" data-n="' +
          n +
          '"><span>' +
          safe(c.title) +
          "</span><code>" +
          safe(c.expected.slice(4)) +
          "</code>" +
          [short.cases[n], c]
            .map(
              (x) =>
                '<span class="' +
                (x.matched ? "yes" : "dim") +
                '">' +
                (x.matched ? "✓ Match" : "— Miss") +
                "</span>",
            )
            .join("") +
          "</button>",
      ).join("") +
      '<div class="footnote">' +
      (i === 10
        ? "5 selected reports  ·  1 run per condition  ·  same model and instructions"
        : "Full context  /  " +
          C.filter((c) => c.cited).length +
          " literal quotes found  ·  " +
          C.filter((c) => c.overlap).length +
          " unique quotes within Git diff context") +
      "</div></div>"
    );
  }
  return column(
    "Aizen Rewind  /  Open source",
    "<em>Replay it</em><br>yourself.",
    "Inspect the prompts, the model output and the patches in Aizen Core.",
    '<a target="_blank" rel="noopener" href="' +
      base +
      '/tree/demo/rewind/examples/rewind">github.com/talmetis-labs/aizen ↗<br><span class="accent">demo/rewind</span> &nbsp; / &nbsp; examples/rewind</a>',
  );
};
function showCase(n) {
  const c = C[n];
  return (
    '<div class="full case">' +
    tag("Evidence   /   Report " + c.id + " of 05") +
    '<div class="top"><h2>' +
    safe(c.title) +
    '</h2><span class="micro">SUBQ SAVANT &nbsp; / &nbsp; FULL CONTEXT</span></div><div class="grid"><div>' +
    C.map(
      (item, j) =>
        '<button class="row ' +
        (j === n ? "active" : "") +
        '" data-n="' +
        j +
        '"><span>' +
        item.id +
        "</span>" +
        safe(item.title) +
        "<span>" +
        (j === n ? "→" : "") +
        "</span></button>",
    ).join("") +
    '</div><div class="panel"><div class="micro">PREDICTED LOCATION &nbsp; / &nbsp; v0.7.7</div><code><a target="_blank" rel="noopener" href="' +
    fileLink(c.file, c.lines) +
    '">' +
    safe(c.file) +
    (c.lines.length === 1 ? ":" + c.lines[0] : "") +
    ' ↗</a></code><div class="quote">' +
    safe(c.quote || "No quote returned") +
    "</div><p>" +
    safe(c.cause) +
    '</p><div class="micro">ACTUAL PATCH &nbsp; / &nbsp; ' +
    safe(c.expected.split("/").pop()) +
    '</div><div class="quote yes" style="color:var(--mint);background:#74ffca0a;border-color:var(--mint)">+ ' +
    safe(c.patch) +
    '</div><div class="bar"><span class="' +
    (c.matched ? "yes" : "dim") +
    '">' +
    (c.matched ? "✓ File match" : "File miss") +
    '</span><span class="micro">' +
    (c.overlap ? "IN DIFF ±3" : c.cited ? "QUOTE FOUND" : "UNVERIFIED") +
    '</span><a target="_blank" rel="noopener" href="' +
    base +
    "/commit/" +
    c.commit +
    '">' +
    c.commit.slice(0, 7) +
    " ↗</a></div></div></div></div>"
  );
}
let capture = false;
const playingOrCapture = () => playing || capture;
let last = -1,
  time = 0,
  selected = -1,
  playing = !matchMedia("(prefers-reduced-motion: reduce)").matches;
let offset = performance.now();
const total = 84;
function render(t) {
  time = Math.min(total, Math.max(0, t));
  let i = seq.findLastIndex((s) => s <= time),
    p = time - seq[i];
  if (i !== last) {
    last = i;
    $("work").innerHTML = selected < 0 ? view(i) : showCase(selected);
    Array.from($("chapters").children).forEach((node, k) =>
      node.classList.toggle("on", k === stops.findLastIndex((s) => s <= i)),
    );
  }
  $("work").style.opacity =
    selected >= 0 || i === 0 ? 1 : 0.25 + 0.75 * smooth((p + 0.08) / 0.3);
  $("work").style.transform =
    "translateY(" + (selected >= 0 ? 0 : 12 * (1 - smooth(p / 0.42))) + "px)";
  if (i === 6) {
    const first = full.stream[0][0],
      lastT = full.stream.at(-1)[0];
    const pos = first + (lastT - first) * clamp((p - 0.2) / 5);
    const el = $("deltas");
    el.textContent = full.stream
      .filter((x) => x[0] <= pos)
      .map((x) => x[1])
      .join("")
      .replaceAll(',"', '\n  "');
    el.scrollTop = el.scrollHeight;
    $("stamp").textContent = "SAVANT 1.4   /   T + " + pos.toFixed(2) + "s";
  }
  if (i === 10 && playingOrCapture()) {
    document.querySelectorAll("button.scoreline").forEach((row, k) => {
      row.querySelectorAll("span:nth-child(n+3)").forEach((cell, n) => {
        cell.style.opacity = smooth((p - 0.4 - 0.34 * k - n * 3.1) / 0.36);
      });
    });
  }
  if (i === 11 && playingOrCapture())
    document
      .querySelectorAll(".rail")
      .forEach((row) =>
        Array.from(row.children).forEach(
          (node, n) => (node.style.opacity = smooth((p - 0.22 * n) / 0.4)),
        ),
      );
  draw(time, i, p);
  $("progress").style.width = (time / total) * 100 + "%";
  $("clock").textContent =
    pad(Math.floor(time / 60)) +
    ":" +
    pad(Math.floor(time) % 60) +
    " / " +
    pad(Math.floor(total / 60)) +
    ":" +
    pad(Math.floor(total) % 60);
  $("play").textContent = playing ? "Ⅱ" : "▶";
}
function seek(t, go, n = -1) {
  selected = n;
  last = -1;
  playing = go;
  offset = performance.now() - 1000 * t;
  render(t);
}
function play() {
  seek(time >= total ? 0 : time, !playing);
}
$("home").onclick = () => seek(0, true);
$("play").onclick = play;
$("work").onclick = (e) => {
  const item = e.target.closest("[data-n]");
  if (item) seek(seq[7] + 0.5, false, Number(item.dataset.n));
};
chapters.forEach((name, k) => {
  let b = document.createElement("button");
  b.textContent = name;
  b.onclick = () => seek(seq[stops[k]] + 0.5, false);
  $("chapters").appendChild(b);
});
window.onkeydown = (e) => {
  if (e.target.matches("button,a")) return;
  if (e.key === " ") {
    e.preventDefault();
    play();
  }
  if (e.key === "ArrowRight" || e.key === "ArrowLeft")
    seek(
      seq[
        Math.min(
          seq.length - 1,
          Math.max(0, last + (e.key === "ArrowRight" ? 1 : -1)),
        )
      ] + 0.5,
      false,
    );
};
window.at = (t) => {
  playing = false;
  capture = true;
  render(t);
  capture = false;
};
function step(now) {
  if (playing) {
    render((now - offset) / 1000);
    if (time >= total) {
      playing = false;
      $("play").textContent = "▶";
    }
  }
  requestAnimationFrame(step);
}
render(playing ? 0 : 0.5);
requestAnimationFrame(step);
