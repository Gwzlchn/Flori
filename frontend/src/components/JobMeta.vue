<script setup lang="ts">
import { computed, ref } from "vue";

import {
  bytes, cacheHitPercent, duration, fileLabel, fileUrl, jobStatusText, platformText, seconds, shortTime, stepLabel,
  stepStatusText, tokens, uncachedInput, usd, type Schemas,
} from "../client";

const props = defineProps<{
  detail: Schemas["JobDetail"];
  log: string;
  now: number;
  domain: string | undefined;
  collection: string | undefined;
  spent: number;
}>();

// Every value is shown as plain text; href only takes the links the server built.
type Row = { label: string; text: string; href?: string; newTab?: boolean; pill?: string };

// The executor opens each attempt's part of job.log with this line (contract 1).
const LOG_HEADER = /^== (\d{2}-[a-z-]+) attempt \d+ ==$/;
const skipText: Record<string, string> = { chinese: "原文是中文,不需要翻译", unknown: "无法判断语言,未翻译", too_long: "篇幅过长,未翻译" };
const callFileText: Record<string, string> = {
  "prompt.md": "发出的 prompt", "call.json": "调用信息", "out.json": "原始输出", "out.txt": "原始输出", "err.txt": "stderr 末尾",
};
const htmlSource: Record<string, string> = { arxiv: "arXiv 官方 HTML", ar5iv: "ar5iv" };
const translationSource: Record<string, string> = { ai: "AI 翻译", subtitle: "中文人工字幕" };
const languageText: Record<string, string> = {
  zh: "中文", en: "英语", ja: "日语", ko: "韩语", fr: "法语", de: "德语", es: "西班牙语", ru: "俄语", other: "其它",
};

// AI call records by job-relative path; null when loading failed. They hold untrusted transcript
// and model text, so they are only ever shown as plain text. Fetched on every open: a running
// call's info is completed when it ends.
const callTexts = ref(new Map<string, string | null>());

type Meta = Schemas["StepInfo"]["meta"];

function stepMeta(name: Schemas["StepName"]): Meta {
  return props.detail.steps.find((step) => step.name === name)?.meta ?? {};
}

function text(meta: Meta, key: string): string | undefined {
  const value = meta[key];
  return typeof value === "string" && value.trim() ? value.trim() : undefined;
}

function number(meta: Meta, key: string): number | undefined {
  const value = meta[key];
  return typeof value === "number" && Number.isFinite(value) ? value : undefined;
}

function list(meta: Meta, key: string): string[] {
  const value = meta[key];
  return Array.isArray(value) ? value.filter((item) => item.trim()) : [];
}

function language(code: string | undefined): string | undefined {
  if (!code || code === "unknown") return undefined;
  return languageText[code] ?? code;
}

function exactCost(usage: Schemas["AiUsage"]): boolean {
  return usage.cost_usd != null && Math.abs(usage.cost_usd - (usage.estimated_cost_usd ?? 0)) < 1e-6;
}

function formatOutput(usage: Schemas["AiUsage"]): string {
  return usage.thinking_tokens > 0
    ? `${tokens(usage.output_tokens)} (含 ${tokens(usage.thinking_tokens)})`
    : tokens(usage.output_tokens);
}

// A few manifest meta values with Chinese labels; abstract, authors, title and vault_path stay out.
// skipped_reason and untranslated_blocks have their own sentences below the step.
function metaChips(meta: Meta): string[] {
  const chips: string[] = [];
  const ms = number(meta, "duration_ms");
  if (ms !== undefined) chips.push(`时长 ${duration(Math.round(ms / 1000))}`);
  const uploader = text(meta, "uploader");
  if (uploader) chips.push(`上传者 ${uploader}`);
  const published = text(meta, "published");
  if (published) chips.push(`发布于 ${published}`);
  const origin = text(meta, "origin");
  const transcribeTool = text(meta, "tool");
  if (origin === "ai") chips.push(`转写来源 AI 视频直读${transcribeTool ? `(${transcribeTool})` : ""}`);
  else if (origin === "ai+subtitle") chips.push(`转写来源 AI${transcribeTool ? `(${transcribeTool})` : ""}(含参考字幕)`);
  const model = text(meta, "model");
  if (model) chips.push(`模型 ${model}`);
  const windows = number(meta, "windows");
  if (windows !== undefined) chips.push(`${windows} 窗口`);
  const lang = text(meta, "language");
  if (lang) chips.push(`语言 ${lang}`);
  const subtitleLang = text(meta, "subtitle_language");
  if (subtitleLang) chips.push(`字幕语言 ${subtitleLang}`);
  const version = text(meta, "version");
  if (version) chips.push(`arXiv 版本 ${version}`);
  const primaryCategory = text(meta, "primary_category");
  if (primaryCategory) chips.push(`分类 ${primaryCategory}`);
  const html = text(meta, "html_source");
  if (html) chips.push(`网页来源 ${htmlSource[html] ?? html}`);
  const translation = text(meta, "translation_source");
  if (translation) chips.push(`译文来源 ${translationSource[translation] ?? translation}`);
  const chunks = number(meta, "chunks");
  if (chunks !== undefined) chips.push(`${chunks} 块`);
  return chips;
}

// Blocks whose reply failed validation twice; they keep the original text.
function untranslated(step: Schemas["StepInfo"]): number {
  const count = step.meta.untranslated_blocks;
  return typeof count === "number" ? count : 0;
}

async function openCall(call: Schemas["AiCall"], event: Event): Promise<void> {
  const base = props.detail.preview_base;
  if (!(event.target as HTMLDetailsElement).open) return;
  await Promise.all(call.files.map(async (path) => {
    try {
      const response = await fetch(fileUrl(base, path));
      callTexts.value.set(path, response.ok ? await response.text() : null);
    } catch {
      callTexts.value.set(path, null);
    }
  }));
}

function callFileKind(path: string): string {
  const name = path.split("/").pop() ?? path;
  const kind = name.slice(name.indexOf(".") + 1);
  return callFileText[kind] ?? kind;
}

// The job files a call sent as images, from its call.json; only plain job-relative paths.
function sentImages(path: string): string[] {
  const raw = callTexts.value.get(path);
  if (!path.endsWith(".call.json") || !raw) return [];
  try {
    const images: unknown = (JSON.parse(raw) as { images?: unknown }).images;
    if (!Array.isArray(images)) return [];
    return images.filter((image): image is string =>
      typeof image === "string" && !image.startsWith("/") && !image.split("/").includes(".."));
  } catch {
    return [];
  }
}

// job.log by step directory name (`<nn>-<name>`); all attempts of a step, headers included.
const stepLogs = computed(() => {
  const parts = new Map<string, string[]>();
  let key = "";
  for (const line of props.log.split("\n")) {
    key = LOG_HEADER.exec(line)?.[1] ?? key;
    if (!key) continue;
    if (!parts.has(key)) parts.set(key, []);
    parts.get(key)?.push(line);
  }
  return new Map([...parts].map(([name, lines]) => [name, lines.join("\n").trimEnd()]));
});

const stepRows = computed(() => props.detail.steps.map((step) => {
  const stepLog = stepLogs.value.get(`${String(step.seq).padStart(2, "0")}-${step.name}`) ?? "";
  const contentLines = stepLog.split("\n").filter((line) => line.trim() && !LOG_HEADER.test(line));
  return {
    step,
    chips: metaChips(step.meta),
    log: stepLog,
    logLines: contentLines.length,
    last: contentLines.at(-1) ?? "",
    untranslated: untranslated(step),
    // Pending steps have no start; a step between automatic retries stays running and keeps counting.
    spent: step.started && (step.finished || step.status === "running")
      ? seconds(step.started, step.finished, props.now)
      : undefined,
  };
}));

const doneCount = computed(() => stepRows.value.filter((row) => row.step.status === "succeeded").length);

// Rows without a value are left out.
function rows(entries: [string, string | undefined, Partial<Row>?][]): Row[] {
  return entries.flatMap(([label, value, extra]) => (value ? [{ label, text: value, ...extra }] : []));
}

function stepToolModel(step: Schemas["StepInfo"]): string {
  const models = [...new Set(step.ai_calls.flatMap((call) => {
    if (call.tool && call.model) return [`${call.tool}/${call.model}`];
    return call.model ? [call.model] : [];
  }))];
  if (models.length) return models.join(", ");
  const ai = props.detail.ai;
  if (!ai) return "-";
  if (step.name === "video-transcribe" && ai.transcribe_tool) {
    return ai.model_transcribe ? `${ai.transcribe_tool}/${ai.model_transcribe}` : ai.transcribe_tool;
  }
  if (step.name === "note") return `${ai.tool}/${ai.model_note}`;
  if (step.name === "translate") return `${ai.translate_tool ?? ai.tool}/${ai.model_translate}`;
  return "-";
}

const aiSteps = computed(() => props.detail.steps
  .filter((step) => step.ai_usage != null || step.ai_calls.length > 0)
  .map((step) => {
    const callMs = step.ai_calls.reduce((sum, call) => sum + (call.duration_ms ?? 0), 0);
    const hasCallMs = step.ai_calls.some((call) => call.duration_ms != null);
    const durationMs = hasCallMs
      ? callMs
      : step.started && step.finished
        ? Math.max(0, Date.parse(step.finished) - Date.parse(step.started))
        : null;
    return {
      name: step.name,
      label: stepLabel(step.name),
      toolModel: stepToolModel(step),
      calls: step.ai_calls.length,
      durationMs,
      usage: step.ai_usage ?? undefined,
    };
  }));

const aiTotals = computed(() => {
  const calls = aiSteps.value.reduce((sum, row) => sum + row.calls, 0);
  const durationMs = aiSteps.value.reduce((sum, row) => sum + (row.durationMs ?? 0), 0);
  return { calls, durationMs, hasDuration: aiSteps.value.some((row) => row.durationMs != null) };
});

const content = computed((): Row[] => {
  const { job } = props.detail;
  const video = job.pipeline === "video";
  const fetched = stepMeta(video ? "video-fetch" : "arxiv-fetch");
  const transcribed = stepMeta("video-transcribe");
  const translated = stepMeta("translate");
  // Trimmed like the meta values, so edge spaces alone never make an 原标题 row.
  const title = job.title?.trim() || job.source_id;
  const original = text(fetched, "title");
  const ms = number(fetched, "duration_ms");
  const [width, height] = [number(fetched, "width"), number(fetched, "height")];
  const fps = number(fetched, "fps");
  const size = number(fetched, "filesize_bytes");
  const origin = text(transcribed, "origin");
  const source = origin === "ai"
    ? "AI 视频直读"
    : origin === "ai+subtitle"
      ? "AI 视频直读(含参考字幕)"
      : undefined;
  const spoken = video ? language(text(transcribed, "language")) : language(text(translated, "language"));
  const categories = list(fetched, "categories");
  const html = text(fetched, "html_source");
  const translation = text(translated, "translation_source");
  return rows([
    ["标题", title],
    ["原标题", original !== title ? original : undefined],
    ["平台", platformText[job.platform]],
    ["来源 ID", job.source_id],
    [video ? "UP 主" : "作者", video ? text(fetched, "uploader") : list(fetched, "authors").join("、")],
    ["发布时间", text(fetched, "published")],
    ["时长", ms === undefined ? undefined : duration(Math.round(ms / 1000))],
    ["分辨率", width && height ? `${width}×${height}` : undefined],
    ["帧率", fps === undefined ? undefined : `${Number(fps.toFixed(2))} fps`],
    ["视频编码", text(fetched, "vcodec")],
    ["音频编码", text(fetched, "acodec")],
    ["文件大小", size === undefined ? undefined : bytes(size)],
    ["标签", list(fetched, "tags").join("、")],
    ["语言", spoken],
    ["转写来源", source],
    ["字幕语言", language(text(fetched, "subtitle_language"))],
    ["中文译文来源", translation ? translationSource[translation] ?? translation : undefined],
    ["arXiv 版本", text(fetched, "version")],
    ["分类", categories.length ? categories.join("、") : text(fetched, "primary_category")],
    ["期刊/会议", text(fetched, "journal_ref")],
    ["备注", text(fetched, "comment")],
    ["网页来源", html ? htmlSource[html] ?? html : undefined],
    ["摘要", text(fetched, "abstract")],
    ["原始链接", job.url, { href: job.url, newTab: true }],
  ]);
});

const processing = computed((): Row[] => {
  const { job, ai, steps } = props.detail;
  const calls = steps.reduce((sum, step) => sum + step.ai_calls.length, 0);
  const models = ai && [ai.tool, `模型 ${ai.model_note}`, `CLI ${ai.cli_version}`].join(" · ");
  const translation = ai && job.translate === "auto" && [
    ai.translate_tool ?? ai.tool,
    `模型 ${ai.model_translate}`,
    ai.translate_cli_version ? `CLI ${ai.translate_cli_version}` : undefined,
  ].filter(Boolean).join(" · ");
  const transcribe = ai?.transcribe_tool && [
    ai.transcribe_tool,
    ai.model_transcribe ? `模型 ${ai.model_transcribe}` : undefined,
    ai.transcribe_cli_version ? `CLI ${ai.transcribe_cli_version}` : undefined,
  ].filter(Boolean).join(" · ");
  return rows([
    ["任务序号", `#${job.id}`],
    ["任务 ID", job.job_key],
    ["状态", jobStatusText[job.status], { pill: `state-${job.status}` }],
    ["领域", props.domain],
    ["集合", props.collection],
    ["翻译设置", job.translate === "auto" ? "自动翻译" : "不翻译"],
    ["创建于", shortTime(job.created)],
    ["更新于", shortTime(job.updated)],
    ["各步共用时", props.spent > 0 ? duration(props.spent) : undefined],
    ["笔记引擎与模型", models || undefined],
    ["翻译引擎与模型", translation || undefined],
    ["转写引擎与模型", transcribe || undefined],
    ["AI 调用次数", calls > 0 ? `${calls} 次` : undefined],
    ["vault 路径", props.detail.vault_path ?? undefined],
    ["Obsidian 链接", props.detail.obsidian_uri ?? undefined, { href: props.detail.obsidian_uri ?? "" }],
  ]);
});

const cards = computed(() => [
  { heading: "内容信息", rows: content.value, files: false },
  { heading: "处理信息", rows: processing.value, files: true },
]);
</script>

<template>
  <section class="card">
    <header class="list-head">
      <h2>处理步骤</h2>
      <small class="meta tabular">
        {{ doneCount }} / {{ stepRows.length }} 步完成<template v-if="spent > 0"> · 共 {{ duration(spent) }}</template>
      </small>
    </header>
    <ol class="step-timeline">
      <li v-for="row in stepRows" :key="row.step.seq" class="step-node">
        <div class="step-rail" aria-hidden="true">
          <span class="step-dot" :class="`state-${row.step.status}`">{{ row.step.seq }}</span>
        </div>
        <div class="step-body">
          <div class="step-top">
            <b class="step-title">{{ stepLabel(row.step.name) }}</b>
            <div class="step-badges">
              <span v-if="row.spent !== undefined" class="meta tabular">{{ duration(row.spent) }}</span>
              <span v-if="row.step.attempts > 1" class="pill state-queued">重试 {{ row.step.attempts }} 次</span>
              <span v-if="row.step.exit_code === 30" class="pill state-failed">凭据失效</span>
              <span class="pill" :class="`state-${row.step.status}`">{{ stepStatusText[row.step.status] }}</span>
            </div>
          </div>
          <p v-if="row.step.error" class="step-alert">{{ row.step.error }}</p>
          <p v-if="row.step.skipped_reason" class="meta">{{ skipText[row.step.skipped_reason] ?? `已跳过:${row.step.skipped_reason}` }}</p>
          <p v-if="row.untranslated > 0" class="meta">{{ row.untranslated }} 段未译,保留原文</p>
          <p v-if="row.step.status === 'running' && row.last" class="meta tail">{{ row.last }}</p>
          <div v-if="row.step.ai_usage || row.chips.length || row.step.files.length" class="chips">
            <span v-if="row.step.ai_usage" class="chip chip-ai">
              AI {{ tokens(row.step.ai_usage.total_tokens) }} · {{ usd(row.step.ai_usage.estimated_cost_usd ?? 0, exactCost(row.step.ai_usage)) }}
            </span>
            <span v-for="chip in row.chips" :key="chip" class="chip">{{ chip }}</span>
            <a
              v-for="file in row.step.files" :key="file.path" class="chip chip-link"
              :href="fileUrl(detail.preview_base, file.path)" target="_blank" rel="noopener"
            >
              {{ fileLabel(file.name, row.step.name === "translate" ? row.step.meta : undefined) }} ↗
            </a>
          </div>
          <details v-if="row.log" class="step-drawer" :open="row.step.status === 'failed'">
            <summary>步骤日志 ({{ row.logLines }} 行)</summary>
            <pre class="log">{{ row.log }}</pre>
          </details>
          <details v-if="row.step.ai_calls.length" class="step-drawer">
            <summary>AI 调用明细 ({{ row.step.ai_calls.length }} 次)</summary>
            <div class="ai-calls">
              <details v-for="call in row.step.ai_calls" :key="call.name" class="ai-call" @toggle="openCall(call, $event)">
                <summary class="meta">
                  #{{ call.index }}
                  <template v-if="call.attempt > 1"> · 第 {{ call.attempt }} 次尝试</template>
                  <template v-if="call.tool && call.model"> · {{ call.tool }}/{{ call.model }}</template>
                  <template v-if="call.duration_ms != null"> · {{ duration(Math.round(call.duration_ms / 1000)) }}</template>
                  <template v-if="call.usage"> · {{ tokens(call.usage.total_tokens) }} · {{ usd(call.usage.estimated_cost_usd ?? 0, call.usage.cost_usd != null) }}</template>
                </summary>
                <div v-for="path in call.files" :key="path" class="ai-file">
                  <div class="row">
                    <small class="meta grow">{{ callFileKind(path) }}</small>
                    <a class="meta" :href="fileUrl(detail.preview_base, path)" target="_blank" rel="noopener">原文件</a>
                  </div>
                  <p v-if="!callTexts.has(path)" class="meta">加载中…</p>
                  <p v-else-if="callTexts.get(path) === null" class="error">加载失败。</p>
                  <pre v-else class="log">{{ callTexts.get(path) || "(空)" }}</pre>
                  <div v-if="sentImages(path).length" class="thumbs">
                    <a v-for="image in sentImages(path)" :key="image" :href="fileUrl(detail.preview_base, image)" target="_blank" rel="noopener">
                      <img :src="fileUrl(detail.preview_base, image)" :alt="image" loading="lazy">
                    </a>
                  </div>
                </div>
              </details>
            </div>
          </details>
        </div>
      </li>
    </ol>
  </section>

  <section v-if="aiSteps.length || detail.ai_usage" class="card stack">
    <h2>AI 费用与用量明细</h2>
    <div class="scroll">
      <table class="grid">
        <thead>
          <tr>
            <th>步骤</th>
            <th>引擎 / 模型</th>
            <th>调用</th>
            <th>耗时</th>
            <th>新输入</th>
            <th>缓存读 (命中率%)</th>
            <th>输出 (含思考)</th>
            <th>费用</th>
          </tr>
        </thead>
        <tbody>
          <tr v-for="row in aiSteps" :key="row.name">
            <th scope="row">{{ row.label }}</th>
            <td><code>{{ row.toolModel }}</code></td>
            <td>{{ row.calls }}</td>
            <td>{{ row.durationMs == null ? "-" : duration(Math.round(row.durationMs / 1000)) }}</td>
            <td>{{ row.usage ? tokens(uncachedInput(row.usage)) : "-" }}</td>
            <td>{{ row.usage ? `${tokens(row.usage.cache_read_tokens)} (${cacheHitPercent(row.usage)}%)` : "-" }}</td>
            <td>{{ row.usage ? formatOutput(row.usage) : "-" }}</td>
            <td><b>{{ row.usage ? usd(row.usage.estimated_cost_usd ?? 0, exactCost(row.usage)) : "-" }}</b></td>
          </tr>
          <tr v-if="detail.ai_usage">
            <th scope="row">合计</th>
            <td>-</td>
            <td>{{ aiTotals.calls }}</td>
            <td>{{ aiTotals.hasDuration ? duration(Math.round(aiTotals.durationMs / 1000)) : "-" }}</td>
            <td>{{ tokens(uncachedInput(detail.ai_usage)) }}</td>
            <td>{{ tokens(detail.ai_usage.cache_read_tokens) }} ({{ cacheHitPercent(detail.ai_usage) }}%)</td>
            <td>{{ formatOutput(detail.ai_usage) }}</td>
            <td><b>{{ usd(detail.ai_usage.estimated_cost_usd ?? 0, exactCost(detail.ai_usage)) }}</b></td>
          </tr>
        </tbody>
      </table>
    </div>
    <p class="meta">Claude CLI 上报为实付费用;agy / codex 为按官方 API 单价折算的等效费用(≈)。</p>
  </section>

  <section v-for="card in cards" :key="card.heading" class="card">
    <h2>{{ card.heading }}</h2>
    <table class="kv">
      <tbody>
        <tr v-for="row in card.rows" :key="row.label">
          <th scope="row">{{ row.label }}</th>
          <td>
            <a v-if="row.href && row.newTab" :href="row.href" target="_blank" rel="noopener">{{ row.text }}</a>
            <a v-else-if="row.href" :href="row.href">{{ row.text }}</a>
            <span v-else-if="row.pill" class="pill" :class="row.pill">{{ row.text }}</span>
            <template v-else>{{ row.text }}</template>
          </td>
        </tr>
      </tbody>
    </table>
    <details v-if="card.files && detail.files.length" class="artifacts">
      <summary class="meta">产物文件 {{ detail.files.length }} 个</summary>
      <ul class="files">
        <li v-for="file in detail.files" :key="file.name">
          <a :href="fileUrl(detail.preview_base, file.path)" target="_blank" rel="noopener">{{ fileLabel(file.name, stepMeta("translate")) }}</a>
          <small class="meta">{{ file.path }}</small>
        </li>
      </ul>
    </details>
  </section>
</template>
