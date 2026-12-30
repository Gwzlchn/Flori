<script setup lang="ts">
import { computed } from "vue";

import {
  bytes, cacheHitPercent, duration, fileLabel, fileUrl, jobStatusText, platformText, shortTime, stepLabel, tokens,
  uncachedInput, usd, type Schemas,
} from "../client";

const props = defineProps<{
  detail: Schemas["JobDetail"]; domain: string | undefined; collection: string | undefined; spent: number;
}>();

// Every value is shown as plain text; href only takes the links the server built.
type Row = { label: string; text: string; href?: string; newTab?: boolean; pill?: string };

const htmlSource: Record<string, string> = { arxiv: "arXiv 官方 HTML", ar5iv: "ar5iv" };
const translationSource: Record<string, string> = { ai: "AI 翻译", subtitle: "中文人工字幕" };
const languageText: Record<string, string> = {
  zh: "中文", en: "英语", ja: "日语", ko: "韩语", fr: "法语", de: "德语", es: "西班牙语", ru: "俄语", other: "其它",
};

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
