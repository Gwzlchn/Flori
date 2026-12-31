<script setup lang="ts">
import { computed, onBeforeUnmount, ref, watch } from "vue";

import { aiToolList, aiToolText, api, failure, feedKindText, jobStatusText, shortTime, type Schemas } from "../client";

const props = defineProps<{
  id: number;
  domains: Schemas["Domain"][];
  collections: Schemas["Collection"][];
  defaultTool?: Schemas["AiTool"] | undefined;
  defaultTranslateTool?: Schemas["AiTool"] | undefined;
  defaultTranscribeTool?: Schemas["AiTool"] | undefined;
}>();
const emit = defineEmits<{ changed: [] }>();

const batch = 20;
const quickPick = 5;
const feedLimit = ref<30 | 100>(30);
const collection = computed(() => props.collections.find((item) => item.id === props.id));
const domain = computed(() => props.domains.find((item) => item.id === collection.value?.domain_id));
const feedUrl = ref(collection.value?.feed?.url ?? "");
const feedAuto = ref(collection.value?.feed?.auto ?? false);
const feedTranslate = ref<Schemas["TranslateMode"]>(collection.value?.feed?.translate ?? "auto");
const list = ref<Schemas["FeedList"]>();
const picked = ref(new Set<string>());
const translate = ref<Schemas["TranslateMode"]>("auto");
const aiTool = ref<Schemas["AiTool"] | "">("");
const translateTool = ref<Schemas["AiTool"] | "">("");
const transcribeTool = ref<Schemas["AiTool"] | "">("");
const busy = ref(false);
const syncBusy = ref(false);
const cooling = ref(false);
// Shown next to the control that caused it; the item list is long on phones.
const status = ref<{ at: "bind" | "refresh" | "submit"; text: string; ok: boolean }>();
let cooldown: number | undefined;
let autoLoadedId: number | undefined;

const open = computed(() => list.value?.items.filter((item) => !item.job) ?? []);
const defaultLabel = computed(() => (props.defaultTool ? `笔记: 默认(${aiToolText[props.defaultTool]})` : "笔记: 默认"));
const defaultTranslateLabel = computed(() => (props.defaultTranslateTool ? `翻译: 默认(${aiToolText[props.defaultTranslateTool]})` : "翻译: 默认"));
const defaultTranscribeLabel = computed(() => (props.defaultTranscribeTool ? `转写: 默认(${aiToolText[props.defaultTranscribeTool]})` : "转写: 默认"));

watch(() => collection.value?.feed, (feed) => {
  feedUrl.value = feed?.url ?? "";
  feedAuto.value = feed?.auto ?? false;
  feedTranslate.value = feed?.translate ?? "auto";
});

watch(
  () => (collection.value?.feed ? props.id : undefined),
  (id) => {
    if (id === undefined) {
      autoLoadedId = undefined;
      return;
    }
    if (autoLoadedId === id) return;
    autoLoadedId = id;
    void refresh(true);
  },
  { immediate: true },
);

onBeforeUnmount(() => window.clearTimeout(cooldown));

function key(item: Schemas["FeedPick"]): string {
  return `${item.platform}:${item.source_id}`;
}

function duration(seconds: number): string {
  const time = [Math.floor(seconds / 60) % 60, seconds % 60].map((part) => String(part).padStart(2, "0")).join(":");
  return seconds >= 3600 ? `${Math.floor(seconds / 3600)}:${time}` : time;
}

function startCooldown(): void {
  window.clearTimeout(cooldown);
  cooling.value = true;
  cooldown = window.setTimeout(() => { cooling.value = false; }, 10_000);
}

function start(clearStatus = true): void {
  busy.value = true;
  if (clearStatus) status.value = undefined;
}

async function bind(url: string | null): Promise<void> {
  start();
  const body: Schemas["SetFeed"] = url
    ? { url, auto: feedAuto.value, translate: feedTranslate.value }
    : { url: null };
  const { data, error, response } = await api.PUT("/api/collections/{id}/feed", {
    params: { path: { id: props.id } }, body,
  }).finally(() => { busy.value = false; });
  if (!data) {
    status.value = { at: "bind", text: failure(error, response), ok: false };
    return;
  }
  list.value = undefined;
  picked.value = new Set();
  status.value = { at: "bind", text: url ? "订阅已保存。" : "已解绑订阅。", ok: true };
  emit("changed");
}

async function saveSettings(): Promise<void> {
  const currentFeed = collection.value?.feed;
  if (!currentFeed) return;
  start();
  const { data, error, response } = await api.PUT("/api/collections/{id}/feed", {
    params: { path: { id: props.id } },
    body: { url: currentFeed.url, auto: feedAuto.value, translate: feedTranslate.value },
  }).finally(() => { busy.value = false; });
  if (!data) {
    feedAuto.value = currentFeed.auto;
    feedTranslate.value = currentFeed.translate;
    status.value = { at: "bind", text: failure(error, response), ok: false };
    return;
  }
  status.value = { at: "bind", text: "追更设置已保存。", ok: true };
  emit("changed");
}

async function sync(): Promise<void> {
  startCooldown();
  syncBusy.value = true;
  start();
  const { data, error, response } = await api.POST("/api/collections/{id}/feed/sync", {
    params: { path: { id: props.id } },
  }).finally(() => {
    syncBusy.value = false;
    busy.value = false;
  });
  if (!data) {
    status.value = { at: "bind", text: failure(error, response), ok: false };
    emit("changed");
    return;
  }
  const jobs = new Map(data.created.map((item) => [key(item), item.job]));
  for (const item of list.value?.items ?? []) {
    const job = jobs.get(key(item));
    if (job) {
      item.job = job;
      picked.value.delete(key(item));
    }
  }
  const text = data.baseline_seeded
    ? "已将现有视频记录为基线,之后新发布的视频才会自动入队。"
    : data.created.length > 0
      ? `已发现并入队 ${data.created.length} 条新视频。`
      : "没有发现新视频。";
  status.value = { at: "bind", text, ok: true };
  emit("changed");
}

async function refresh(quiet = false): Promise<void> {
  // The upstream sites rate-limit; one refresh per 10s is plenty.
  if (!quiet) startCooldown();
  start(!quiet);
  const { data, error, response } = await api.GET("/api/collections/{id}/feed", {
    params: { path: { id: props.id }, query: { limit: feedLimit.value } },
  }).finally(() => { busy.value = false; });
  if (!data) {
    if (quiet && response.status === 409) return;
    status.value = { at: "refresh", text: failure(error, response), ok: false };
    emit("changed");
    return;
  }
  if (quiet) startCooldown();
  list.value = data;
  picked.value = new Set();
  emit("changed");
}

function toggle(item: Schemas["FeedItem"]): void {
  const next = new Set(picked.value);
  if (!next.delete(key(item)) && next.size < batch) next.add(key(item));
  picked.value = next;
}

async function submit(): Promise<void> {
  const items = open.value.filter((item) => picked.value.has(key(item)))
    .map((item) => ({ platform: item.platform, source_id: item.source_id }));
  start();
  const body: Schemas["FeedSubmit"] = {
    items,
    translate: translate.value,
    ...(aiTool.value ? { ai_tool: aiTool.value } : {}),
    ...(translate.value !== "off" && translateTool.value ? { translate_tool: translateTool.value } : {}),
    ...(transcribeTool.value ? { transcribe_tool: transcribeTool.value } : {}),
  };
  const { data, error, response } = await api.POST("/api/collections/{id}/feed/jobs", {
    params: { path: { id: props.id } }, body,
  }).finally(() => { busy.value = false; });
  if (!data) {
    status.value = { at: "submit", text: failure(error, response), ok: false };
    return;
  }
  const jobs = new Map([...data.created, ...data.skipped].map((item) => [key(item), item.job]));
  for (const item of list.value?.items ?? []) {
    const job = jobs.get(key(item));
    if (job) item.job = job;
  }
  picked.value = new Set();
  const skipped = data.skipped.length ? `,${data.skipped.length} 条之前已投递` : "";
  status.value = { at: "submit", text: `已投递 ${data.created.length} 条${skipped}。`, ok: true };
}
</script>

<template>
  <p v-if="!collection" class="empty">集合不存在。<a href="/taxonomy">回到领域与订阅</a></p>
  <div v-else class="stack">
    <section class="card stack">
      <div>
        <p class="meta"><a href="/taxonomy">领域与订阅</a> / {{ domain?.name }}</p>
        <h2>{{ collection.name }} 的订阅</h2>
        <p class="meta">
          {{ collection.feed ? `已绑定 ${feedKindText[collection.feed.kind]}` : "还没有绑定订阅" }}。
          支持 B站 UP 主投稿、合集、系列、公开收藏夹,YouTube 频道和播放列表。
        </p>
      </div>
      <form class="row" @submit.prevent="bind(feedUrl.trim())">
        <input v-model="feedUrl" class="grow" type="text" inputmode="url" autocomplete="off" placeholder="订阅来源链接" aria-label="订阅来源链接">
        <button class="btn primary" :disabled="busy || !feedUrl.trim()">保存</button>
        <button v-if="collection.feed" type="button" class="btn danger-outline" :disabled="busy" @click="bind(null)">解绑</button>
      </form>
      <template v-if="collection.feed">
        <div class="row">
          <label class="row">
            <input v-model="feedAuto" type="checkbox" :disabled="busy" @change="saveSettings">
            <span>自动追更</span>
          </label>
          <select v-model="feedTranslate" aria-label="追更翻译设置" :disabled="busy" @change="saveSettings">
            <option value="auto">自动翻译</option>
            <option value="off">不翻译</option>
          </select>
          <button type="button" class="btn" :disabled="busy || cooling" @click="sync">
            {{ syncBusy ? "检查中…" : "立即检查追更" }}
          </button>
        </div>
        <p v-if="collection.feed.last_checked" class="meta">上次检查 {{ shortTime(collection.feed.last_checked) }}</p>
        <p v-if="collection.feed.last_error" class="error">{{ collection.feed.last_error }}</p>
      </template>
      <p v-if="status?.at === 'bind'" :class="status.ok ? 'ok' : 'error'">{{ status.text }}</p>
    </section>

    <section v-if="collection.feed" class="card stack">
      <header class="row">
        <h2 class="grow">{{ list?.title || "最近更新" }}</h2>
        <select v-model.number="feedLimit" aria-label="拉取条数" :disabled="busy || cooling" @change="refresh()">
          <option :value="30">最近 30 条</option>
          <option :value="100">最近 100 条</option>
        </select>
        <button type="button" class="btn" :disabled="busy || cooling" @click="refresh()">{{ busy && !list ? "获取中…" : "更新" }}</button>
      </header>
      <p v-if="status?.at === 'refresh'" class="error">{{ status.text }}</p>
      <p v-if="!list" class="empty">点"更新"列出最近 {{ feedLimit }} 条。</p>
      <template v-else>
        <div class="row">
          <button type="button" class="btn" :disabled="!open.length" @click="picked = new Set(open.slice(0, quickPick).map(key))">选最近 {{ quickPick }} 条未投递</button>
          <button type="button" class="btn" :disabled="!open.length" @click="picked = new Set(open.slice(0, batch).map(key))">全选未投递(最多 {{ batch }})</button>
          <button type="button" class="btn" :disabled="!picked.size" @click="picked = new Set()">清空</button>
          <span class="grow meta">已选 {{ picked.size }} / {{ batch }}</span>
        </div>
        <ul class="feed-items">
          <li v-for="item in list.items" :key="key(item)">
            <label class="row">
              <input type="checkbox" :checked="picked.has(key(item))" :disabled="!!item.job || (!picked.has(key(item)) && picked.size >= batch)" @change="toggle(item)">
              <span class="grow">
                {{ item.title }}
                <small class="meta">{{ [item.published, item.duration_s == null ? null : duration(item.duration_s)].filter(Boolean).join(" · ") }}</small>
              </span>
              <a v-if="item.job" class="pill" :class="`state-${item.job.status}`" :href="`/jobs/${item.job.id}`">{{ jobStatusText[item.job.status] }}</a>
            </label>
          </li>
        </ul>
        <p v-if="!list.items.length" class="empty">来源里没有可投递的条目。</p>
        <div class="row feed-submit">
          <select v-model="translate" aria-label="翻译">
            <option value="auto">自动翻译</option>
            <option value="off">不翻译</option>
          </select>
          <select v-model="aiTool" aria-label="笔记引擎">
            <option value="">{{ defaultLabel }}</option>
            <option v-for="tool in aiToolList" :key="tool" :value="tool">笔记: {{ aiToolText[tool] }}</option>
          </select>
          <select v-model="translateTool" aria-label="翻译引擎" :disabled="translate === 'off'">
            <option value="">{{ defaultTranslateLabel }}</option>
            <option v-for="tool in aiToolList" :key="tool" :value="tool">翻译: {{ aiToolText[tool] }}</option>
          </select>
          <select v-model="transcribeTool" aria-label="转写引擎">
            <option value="">{{ defaultTranscribeLabel }}</option>
            <option v-for="tool in aiToolList" :key="tool" :value="tool">转写: {{ aiToolText[tool] }}</option>
          </select>
          <button type="button" class="btn primary" :disabled="busy || !picked.size" @click="submit">投递所选 {{ picked.size }} 条</button>
        </div>
        <p v-if="status?.at === 'submit'" :class="status.ok ? 'ok' : 'error'">{{ status.text }}</p>
      </template>
    </section>
  </div>
</template>
