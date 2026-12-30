<script setup lang="ts">
import { computed, onMounted, ref } from "vue";

import {
  api, bytes, cacheHitPercent, duration, failure, shortTime, stepLabel, tokens, uncachedInput, usd, type Schemas,
} from "../client";

// The three levels follow the vault layout of contract 2. The not-doing list carries only the
// item names of docs/scope.md; the reasons and the conditions to reconsider live there alone.
const levels = [
  { name: "领域", what: "一级分类,投递时必选", folder: "<vault>/<领域>/" },
  { name: "集合", what: "领域内的专题或一个订阅来源,可以不选", folder: "<领域>/<集合>/,没选时是 unsorted/" },
  { name: "笔记", what: "一次成功的任务发布出的自包含文件夹", folder: "<集合>/<日期>-<bili|yt|arxiv>-<来源 ID>/" },
];
const excluded = [
  "PDF、网页文章、音频、本地视频",
  "站内搜索",
  "标签、阅读状态、评分的网页管理",
  "术语与概念库、知识图谱、主题页",
  "站内问答、周报",
  "SRS 与复习排期",
  "MCP",
  "AI 评审打分",
  "可编辑的设置页",
  "多 worker、声明式流水线",
  "导出命令、静态站生成",
  "vault 备份与快照",
];

const info = ref<Schemas["SystemInfo"]>();
const message = ref("");

type Row = { label: string; text: string; pill?: string };

function configured(label: string, value: boolean): Row {
  return { label, text: value ? "已配置" : "未配置", pill: value ? "state-succeeded" : "" };
}

function exactCost(usage: Schemas["AiUsage"]): boolean {
  return usage.cost_usd != null && Math.abs(usage.cost_usd - (usage.estimated_cost_usd ?? 0)) < 1e-6;
}

function formatOutput(usage: Schemas["AiUsage"]): string {
  return usage.thinking_tokens > 0
    ? `${tokens(usage.output_tokens)} (含 ${tokens(usage.thinking_tokens)})`
    : tokens(usage.output_tokens);
}

const kpis = computed(() => {
  const system = info.value;
  if (!system) return [];
  const { today, last_7d: last7d, total } = system.ai_usage;
  return [
    {
      label: "今日等效费用",
      value: usd(today.usage.estimated_cost_usd ?? 0, exactCost(today.usage)),
      sub: `${today.calls} 次调用 · ${tokens(today.usage.total_tokens)} tok`,
    },
    {
      label: "近 7 天等效费用",
      value: usd(last7d.usage.estimated_cost_usd ?? 0, exactCost(last7d.usage)),
      sub: `${last7d.calls} 次调用 · ${tokens(last7d.usage.total_tokens)} tok`,
    },
    {
      label: "累计等效费用",
      value: usd(total.usage.estimated_cost_usd ?? 0, exactCost(total.usage)),
      sub: `${total.calls} 次调用 · ${tokens(total.usage.total_tokens)} tok`,
    },
    {
      label: "单篇平均费用",
      value: system.notes > 0 ? usd((total.usage.estimated_cost_usd ?? 0) / system.notes, false) : "-",
      sub: `共 ${system.notes} 篇已发布笔记`,
    },
  ];
});

const cards = computed((): { heading: string; rows: Row[] }[] => {
  const system = info.value;
  if (!system) return [];
  const { disk_free_bytes: free, disk_total_bytes: total } = system;
  const disk = free == null || total == null || total <= 0
    ? "unknown"
    : `剩余 ${bytes(free)},共 ${bytes(total)}(已用 ${Math.round((1 - free / total) * 100)}%)`;
  return [
    { heading: "版本与 AI", rows: [
      { label: "版本", text: `v${system.version}` },
      { label: "构建提交", text: system.commit },
      { label: "默认笔记引擎", text: `${system.ai.tool} · ${system.ai.model_note}` },
      { label: "默认翻译引擎", text: `${system.translate_tool} · ${system.translate_model}` },
      { label: "默认转写引擎", text: `${system.transcribe_tool} · ${system.video_model}` },
      ...system.ai_tools.flatMap((t) => [
        { label: `${t.tool} CLI`, text: t.cli_version },
        { label: `${t.tool} 模型`, text: `笔记 ${t.model_note} · 翻译 ${t.model_translate}${t.model_transcribe ? ` · 转写 ${t.model_transcribe}` : ""}` },
      ]),
    ] },
    { heading: "来源与工具", rows: [
      configured("B站登录态", system.bili_login),
      configured("代理", system.proxy),
      { label: "yt-dlp 版本", text: system.ytdlp_version },
    ] },
    { heading: "存储与内容", rows: [
      { label: "数据目录", text: system.data_dir },
      { label: "vault 名", text: system.vault_name },
      { label: "磁盘", text: disk },
      { label: "领域", text: `${system.domains} 个` },
      { label: "集合", text: `${system.collections} 个` },
      { label: "已发布笔记", text: `${system.notes} 篇` },
    ] },
  ];
});

onMounted(async () => {
  const { data, error, response } = await api.GET("/api/system");
  if (data) info.value = data;
  else message.value = failure(error, response);
});
</script>

<template>
  <div class="stack">
    <section class="card about-text">
      <h1>关于 Flori</h1>
      <p>Flori 是单人自用的学习笔记生成器:把想学的 B站、YouTube 视频和 arXiv 论文变成归自己所有的 Markdown 笔记。它只保证三件事:摄入可靠,笔记易读,文件归你。</p>
      <h2>领域、集合、笔记</h2>
      <p class="meta">分类只有两级,每一级就是 vault 里的一层文件夹。名字建好后不能改;发布后的笔记归你,服务端不再改也不删。</p>
      <div class="scroll">
        <table class="grid">
          <thead><tr><th>层</th><th>是什么</th><th>vault 里的文件夹</th></tr></thead>
          <tbody>
            <tr v-for="level in levels" :key="level.name">
              <th scope="row">{{ level.name }}</th><td>{{ level.what }}</td><td><code>{{ level.folder }}</code></td>
            </tr>
          </tbody>
        </table>
      </div>
      <h2>不做什么</h2>
      <ul class="excluded">
        <li v-for="what in excluded" :key="what">{{ what }}</li>
      </ul>
      <p class="meta">每一项的原因与重新考虑的条件写在代码仓库的 docs/scope.md,那里是范围的唯一权威。</p>
    </section>

    <section class="card">
      <h2>系统</h2>
      <p v-if="message" class="error">{{ message }}</p>
      <p v-else-if="!info" class="empty">加载中…</p>
      <div v-else class="system">
        <div v-for="card in cards" :key="card.heading">
          <h3>{{ card.heading }}</h3>
          <table class="kv">
            <tbody>
              <tr v-for="row in card.rows" :key="row.label">
                <th scope="row">{{ row.label }}</th>
                <td>
                  <span v-if="row.pill !== undefined" class="pill" :class="row.pill">{{ row.text }}</span>
                  <template v-else>{{ row.text }}</template>
                </td>
              </tr>
            </tbody>
          </table>
        </div>
        <div>
          <h3>近四周投递</h3>
          <table class="kv">
            <tbody>
              <tr v-for="(week, index) in info.weeks" :key="week.start">
                <th scope="row">{{ index === 0 ? "本周" : `${week.start} 起` }}</th>
                <td>
                  <div class="row">
                    <span class="grow">{{ week.submitted }} 次</span>
                    <span class="pill" :class="week.met ? 'state-succeeded' : index === 0 ? 'state-queued' : ''">
                      {{ week.met ? "达标" : index === 0 ? `还差 ${info.weekly_goal - week.submitted} 次` : "未达标" }}
                    </span>
                  </div>
                </td>
              </tr>
            </tbody>
          </table>
          <p class="meta">每周至少投递 {{ info.weekly_goal }} 次算达标,按创建的任务计,不论结果。</p>
        </div>
      </div>
    </section>

    <section v-if="info" class="card stack">
      <h2>AI 用量统计</h2>
      <div class="stat-grid">
        <div v-for="item in kpis" :key="item.label" class="stat-card">
          <span class="stat-label">{{ item.label }}</span>
          <strong class="stat-value">{{ item.value }}</strong>
          <small class="stat-sub">{{ item.sub }}</small>
        </div>
      </div>
      <div class="scroll">
        <table class="grid">
          <thead>
            <tr>
              <th>范围</th>
              <th>调用</th>
              <th>成功 / 失败</th>
              <th>总耗时</th>
              <th>新输入</th>
              <th>缓存命中 (命中率%)</th>
              <th>输出 (含思考)</th>
              <th>总 Token</th>
              <th>等效费用</th>
            </tr>
          </thead>
          <tbody>
            <tr v-for="[label, bucket] in ([['今日', info.ai_usage.today], ['近 7 天', info.ai_usage.last_7d], ['累计', info.ai_usage.total]] as const)" :key="label">
              <th scope="row">{{ label }}</th>
              <td>{{ bucket.calls }}</td>
              <td>{{ bucket.ok_calls }} / {{ bucket.failed_calls }}</td>
              <td>{{ duration(Math.round(bucket.duration_ms / 1000)) }}</td>
              <td>{{ tokens(uncachedInput(bucket.usage)) }}</td>
              <td>{{ tokens(bucket.usage.cache_read_tokens) }} ({{ cacheHitPercent(bucket.usage) }}%)</td>
              <td>{{ formatOutput(bucket.usage) }}</td>
              <td><b>{{ tokens(bucket.usage.total_tokens) }}</b></td>
              <td><b>{{ usd(bucket.usage.estimated_cost_usd ?? 0, exactCost(bucket.usage)) }}</b></td>
            </tr>
          </tbody>
        </table>
      </div>
      <h3>按模型分布</h3>
      <p v-if="!info.ai_usage.by_model.length" class="empty">暂无 AI 调用记录。</p>
      <div v-else class="scroll">
        <table class="grid">
          <thead>
            <tr>
              <th>引擎</th>
              <th>模型</th>
              <th>调用</th>
              <th>成功 / 失败</th>
              <th>耗时</th>
              <th>新输入</th>
              <th>缓存读</th>
              <th>输出 (思考)</th>
              <th>总 Token</th>
              <th>等效费用</th>
            </tr>
          </thead>
          <tbody>
            <tr v-for="row in info.ai_usage.by_model" :key="`${row.tool}:${row.model}`">
              <td>{{ row.tool }}</td>
              <td><code>{{ row.model }}</code></td>
              <td>{{ row.calls }}</td>
              <td>{{ row.ok_calls }} / {{ row.failed_calls }}</td>
              <td>{{ duration(Math.round(row.duration_ms / 1000)) }}</td>
              <td>{{ tokens(uncachedInput(row.usage)) }}</td>
              <td>{{ tokens(row.usage.cache_read_tokens) }}</td>
              <td>{{ formatOutput(row.usage) }}</td>
              <td><b>{{ tokens(row.usage.total_tokens) }}</b></td>
              <td><b>{{ usd(row.usage.estimated_cost_usd ?? 0, exactCost(row.usage)) }}</b></td>
            </tr>
          </tbody>
        </table>
      </div>
      <p class="meta">Claude CLI 上报为 API 实付费用;agy / codex 订阅额度按 config/ai.json 中官方 API 单价折算等效费用(≈),仅供横向比较与预算参考。</p>
    </section>

    <section v-if="info" class="card stack">
      <h2>最近 AI 调用日志</h2>
      <p v-if="!info.ai_usage.recent_calls.length" class="empty">暂无 AI 调用记录。</p>
      <div v-else class="scroll">
        <table class="grid">
          <thead>
            <tr>
              <th>时间</th>
              <th>任务</th>
              <th>步骤</th>
              <th>引擎 / 模型</th>
              <th>耗时</th>
              <th>输入 / 输出 / 总 Token</th>
              <th>费用</th>
              <th>状态</th>
            </tr>
          </thead>
          <tbody>
            <tr v-for="call in info.ai_usage.recent_calls" :key="`${call.job_id}:${call.name}`">
              <td>{{ call.started ? shortTime(call.started) : "-" }}</td>
              <td><a :href="`/jobs/${call.job_id}/meta`">#{{ call.job_id }} {{ call.job_title ? call.job_title.slice(0, 18) : "" }}</a></td>
              <td>{{ call.step === "video-transcribe" || call.step === "note" || call.step === "translate" ? stepLabel(call.step) : call.step }}</td>
              <td><code>{{ call.tool }}/{{ call.model }}</code></td>
              <td>{{ call.duration_ms == null ? "-" : duration(Math.round(call.duration_ms / 1000)) }}</td>
              <td>
                <template v-if="call.usage">{{ tokens(call.usage.input_tokens) }} / {{ tokens(call.usage.output_tokens) }} / <b>{{ tokens(call.usage.total_tokens) }}</b></template>
                <template v-else>-</template>
              </td>
              <td>{{ call.usage ? usd(call.usage.estimated_cost_usd ?? 0, call.usage.cost_usd != null) : "-" }}</td>
              <td>
                <span class="pill" :class="call.outcome === 'ok' ? 'state-succeeded' : call.outcome === 'failed' ? 'state-failed' : ''">
                  {{ call.outcome === "ok" ? "成功" : call.outcome === "failed" ? "失败" : call.outcome ?? "未知" }}
                </span>
              </td>
            </tr>
          </tbody>
        </table>
      </div>
    </section>
  </div>
</template>
