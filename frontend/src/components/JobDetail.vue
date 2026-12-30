<script setup lang="ts">
import { computed, nextTick, onBeforeUnmount, onMounted, ref, watch } from "vue";

import {
  api, duration, failedAt, failure, fileLabel, fileText, fileUrl, isActive, jobStatusText, platformText, seconds, shortTime,
  tokens, usd, type Schemas,
} from "../client";
import JobMeta from "./JobMeta.vue";
import MarkdownView from "./MarkdownView.vue";

interface HeadingItem {
  id: string;
  level: 2 | 3;
  text: string;
}

// `tab` is the path segment after /jobs/<id>/: a logical .md file name or "meta"; empty or
// unknown shows the note. App keeps this component mounted while only the tab changes.
const props = defineProps<{ id: number; tab: string; domains: Schemas["Domain"][]; collections: Schemas["Collection"][] }>();

const docOrder = ["note", "translation", "original", "transcript"];
const META_TAB = "meta";

function exactCost(usage: Schemas["AiUsage"]): boolean {
  return usage.cost_usd != null && Math.abs(usage.cost_usd - (usage.estimated_cost_usd ?? 0)) < 1e-6;
}

const detail = ref<Schemas["JobDetail"]>();
const missing = ref(false);
const log = ref("");
const player = ref<HTMLVideoElement>();
const message = ref("");
const busy = ref(false);
const headings = ref<HeadingItem[]>([]);
const activeHeading = ref("");
const tocNav = ref<HTMLElement>();
// Job-relative path -> Markdown text; null when loading failed. Finished step files never change.
const texts = ref(new Map<string, string | null>());
// Wall clock of the last poll; running steps count up from their start with it.
const now = ref(Date.now());
let offset = 0;
let polling = false;
let timer: number | undefined;
let raf = 0;

const job = computed(() => detail.value?.job);
const domainName = computed(() => props.domains.find((item) => item.id === job.value?.domain_id)?.name);
const collectionName = computed(() => props.collections.find((item) => item.id === job.value?.collection_id)?.name);
const place = computed(() => [domainName.value, collectionName.value].filter(Boolean).join(" / "));
const translateMeta = computed(() => detail.value?.steps.find((step) => step.name === "translate")?.meta);
const docs = computed(() => (detail.value?.files ?? [])
  .filter((file) => file.path.endsWith(".md"))
  .sort((a, b) => rank(a.name) - rank(b.name)));
// Real links, so back, forward and copying the address work; App navigates them in place.
const tabs = computed(() => [
  { name: "note", label: fileText.note, href: `/jobs/${props.id}` },
  ...docs.value.filter((file) => file.name !== "note")
    .map((file) => ({ name: file.name, label: fileLabel(file.name, translateMeta.value), href: `/jobs/${props.id}/${file.name}` })),
  { name: META_TAB, label: "元信息", href: `/jobs/${props.id}/${META_TAB}` },
]);
const active = computed(() => (tabs.value.some((item) => item.name === props.tab) ? props.tab : "note"));
const current = computed(() => (active.value === META_TAB ? undefined : docs.value.find((file) => file.name === active.value)));
const video = computed(() => detail.value?.files.find((file) => file.name === "video"));
const showVideo = computed(() => active.value === "note" || active.value === "transcript");
const total = computed(() => (detail.value?.steps ?? []).reduce((sum, step) => (
  step.started && (step.finished || step.status === "running")
    ? sum + seconds(step.started, step.finished, now.value)
    : sum
), 0));
const failedStep = computed(() => detail.value?.steps.find((step) => step.status === "failed"));
const hasActions = computed(() => Boolean(
  detail.value?.ai_usage
  || detail.value?.obsidian_uri
  || job.value?.status === "failed"
  || job.value?.status === "canceled"
  || (job.value && isActive(job.value.status)),
));

function rank(name: string): number {
  const index = docOrder.indexOf(name);
  return index < 0 ? docOrder.length : index;
}

async function refresh(): Promise<void> {
  const { data, response } = await api.GET("/api/jobs/{id}", { params: { path: { id: props.id } } });
  if (data) detail.value = data;
  else if (response.status === 404) missing.value = true;
}

// Returns whether new text arrived, so a finished job can drain the rest of its log.
async function pullLog(): Promise<boolean> {
  const { data } = await api.GET("/api/jobs/{id}/logs", { params: { path: { id: props.id }, query: { offset } } });
  if (!data) return false;
  offset = data.next_offset;
  if (!data.text) return false;
  log.value += data.text;
  return true;
}

async function loop(): Promise<void> {
  try {
    await Promise.all([refresh(), pullLog()]);
    now.value = Date.now();
    if (missing.value || (job.value && !isActive(job.value.status))) {
      polling = false;
      let more = true;
      while (more) more = await pullLog();
    }
  } catch {
    // A dropped request is retried on the next round.
  }
  if (polling) timer = window.setTimeout(() => void loop(), 1500);
}

function watchJob(): void {
  if (polling) return;
  polling = true;
  void loop();
}

async function act(action: "retry" | "cancel"): Promise<void> {
  if (action === "cancel" && !window.confirm("取消这个任务?正在运行的步骤会被终止。")) return;
  busy.value = true;
  message.value = "";
  const options = { params: { path: { id: props.id } } };
  const { error, response } = await (action === "retry"
    ? api.POST("/api/jobs/{id}/retry", options)
    : api.POST("/api/jobs/{id}/cancel", options)).finally(() => { busy.value = false; });
  if (!response.ok) {
    message.value = failure(error, response);
    return;
  }
  await refresh();
  watchJob();
}

// A timestamp clicked far down the note: bring the player back into view so the moment is seen,
// not only heard. Seeking before the metadata has loaded is kept by the browser as the start time.
// A time past the end is ignored: the browser would clamp it to the end and stop there.
function seek(at: number): void {
  const element = player.value;
  if (!element || at >= element.duration) return;
  element.currentTime = at;
  void element.play().catch(() => undefined);
  element.scrollIntoView({ block: "nearest", behavior: "smooth" });
}

async function load(path: string): Promise<void> {
  if (texts.value.has(path) || !detail.value) return;
  const response = await fetch(fileUrl(detail.value.preview_base, path));
  texts.value.set(path, response.ok ? await response.text() : null);
}

function updateActiveHeading(): void {
  const list = headings.value;
  if (list.length < 3 || active.value === META_TAB) {
    activeHeading.value = "";
    return;
  }
  let currentId = list[0]?.id ?? "";
  for (const item of list) {
    const el = document.getElementById(item.id);
    if (el && el.getBoundingClientRect().top <= 132) currentId = item.id;
  }
  if (activeHeading.value === currentId) return;
  activeHeading.value = currentId;
  const box = tocNav.value?.parentElement;
  const link = tocNav.value?.querySelector<HTMLElement>(`[data-toc="${currentId}"]`);
  if (!box || !link) return;
  const boxRect = box.getBoundingClientRect();
  const linkRect = link.getBoundingClientRect();
  const top = linkRect.top - boxRect.top + box.scrollTop;
  const bottom = top + linkRect.height;
  if (top < box.scrollTop + 12) box.scrollTop = Math.max(0, top - 12);
  else if (bottom > box.scrollTop + box.clientHeight - 12) box.scrollTop = bottom - box.clientHeight + 12;
}

function onScroll(): void {
  if (raf) return;
  raf = window.requestAnimationFrame(() => {
    raf = 0;
    updateActiveHeading();
  });
}

function setHeadings(items: HeadingItem[]): void {
  headings.value = items;
  void nextTick(updateActiveHeading);
}

function jump(event: MouseEvent, id: string): void {
  event.preventDefault();
  activeHeading.value = id;
  document.getElementById(id)?.scrollIntoView({ behavior: "smooth", block: "start" });
}

watch(() => current.value?.path, (path) => { if (path) void load(path).catch(() => texts.value.set(path, null)); });
watch(current, (file) => { if (!file) headings.value = []; });
watch(active, () => { void nextTick(updateActiveHeading); });
// A hidden player has no controls in view, so it must not keep playing there.
watch(showVideo, (shown) => { if (!shown) player.value?.pause(); });
onMounted(() => {
  watchJob();
  window.addEventListener("scroll", onScroll, { passive: true });
});
onBeforeUnmount(() => {
  polling = false;
  window.clearTimeout(timer);
  window.removeEventListener("scroll", onScroll);
  window.cancelAnimationFrame(raf);
});
</script>

<template>
  <p v-if="missing" class="empty">任务不存在。<a href="/">回到笔记列表</a></p>
  <p v-else-if="!detail || !job" class="empty">加载中…</p>
  <div v-else class="stack job-page">
    <header class="card head">
      <div class="grow">
        <h1>{{ job.title || job.source_id }}</h1>
        <p class="meta head-meta">
          <span class="pill" :class="`state-${job.status}`">{{ jobStatusText[job.status] }}</span>#{{ job.id }} · {{ platformText[job.platform] }} · {{ place }} · {{ shortTime(job.created) }}
          <template v-if="detail.ai"> · {{ detail.ai.tool }}</template>
          · {{ job.translate === "auto" ? "自动翻译" : "不翻译" }}
          <template v-if="total > 0"> · 用时 {{ duration(total) }}</template>
          · <a :href="job.url" target="_blank" rel="noopener">原始链接</a>
        </p>
        <p v-if="failedStep" class="error">{{ failedAt(failedStep.name) }} · <a :href="`/jobs/${job.id}/meta`">查看步骤日志</a></p>
      </div>
      <div v-if="hasActions" class="row head-actions">
        <a v-if="detail.ai_usage" class="btn" :href="`/jobs/${job.id}/meta`">
          AI {{ tokens(detail.ai_usage.total_tokens) }} · {{ usd(detail.ai_usage.estimated_cost_usd ?? 0, exactCost(detail.ai_usage)) }}
        </a>
        <a v-if="detail.obsidian_uri" class="btn primary" :href="detail.obsidian_uri">在 Obsidian 中打开</a>
        <button v-if="job.status === 'failed' || job.status === 'canceled'" type="button" class="btn" :disabled="busy" @click="act('retry')">重试</button>
        <button v-if="isActive(job.status)" type="button" class="btn danger-outline" :disabled="busy" @click="act('cancel')">取消</button>
      </div>
      <p v-if="message" class="error full">{{ message }}</p>
    </header>

    <nav class="tabs">
      <a v-for="item in tabs" :key="item.name" :href="item.href" :aria-current="active === item.name ? 'page' : undefined">{{ item.label }}</a>
    </nav>
    <JobMeta v-if="active === META_TAB" :detail :log :now :domain="domainName" :collection="collectionName" :spent="total" />
    <!-- v-show keeps the player mounted so its playback position survives switching to 元信息; hiding pauses it. -->
    <div v-show="active !== META_TAB" class="doc-shell" :class="{ 'with-toc': headings.length >= 3 }">
      <aside v-if="headings.length >= 3" class="card toc-side" aria-label="目录">
        <div class="toc-head">
          <span>目录</span>
          <small>{{ headings.length }} 节</small>
        </div>
        <nav ref="tocNav" aria-label="文章目录">
          <a
            v-for="item in headings" :key="item.id" :href="`#${item.id}`" :data-toc="item.id"
            :class="{ sub: item.level === 3, on: activeHeading === item.id }" @click="jump($event, item.id)"
          >
            {{ item.text }}
          </a>
        </nav>
      </aside>
      <section class="card doc-card">
        <video
          v-if="video" v-show="showVideo" ref="player" class="video" controls preload="metadata"
          :src="fileUrl(detail.preview_base, video.path)"
        />
        <p v-if="!current" class="empty">笔记生成后在这里预览。<a :href="`/jobs/${job.id}/meta`">查看处理步骤</a></p>
        <p v-else-if="!texts.has(current.path)" class="empty">加载中…</p>
        <p v-else-if="texts.get(current.path) === null" class="error">文件加载失败。</p>
        <MarkdownView
          v-else :source="texts.get(current.path) ?? ''" :base="detail.preview_base"
          :assets="detail.assets" :seekable="Boolean(video)" @seek="seek" @headings="setHeadings"
        />
      </section>
    </div>
  </div>
</template>
