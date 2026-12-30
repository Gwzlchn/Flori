<script setup lang="ts">
import { computed, ref } from "vue";

import { api, failure, feedKindText, shortTime, type Schemas } from "../client";

const props = defineProps<{ domains: Schemas["Domain"][]; collections: Schemas["Collection"][] }>();
const emit = defineEmits<{ changed: [] }>();

// Same rule as the server (contract 3): names become vault folders and the domain an Obsidian
// tag, and cannot be renamed.
const forbidden = /[\s\p{Cc}\u00ad\u061c\u180e\u200b\u200e\u200f\u202a-\u202e\u2060-\u2064\u2066-\u206f\ufeff/\\:*?"<>|#^[\],;]/u;
const domainName = ref("");
const collectionNames = ref<Record<number, string>>({});
const message = ref("");
const busy = ref(false);
const syncing = ref<Record<number, boolean>>({});
const syncStatus = ref<Record<number, { ok: boolean; text: string }>>({});

const subscribed = computed(() => props.collections.flatMap((collection) => {
  if (!collection.feed) return [];
  const domainName = props.domains.find((d) => d.id === collection.domain_id)?.name ?? "";
  return [{ collection, feed: collection.feed, domainName }];
}));

function valid(name: string): boolean {
  const length = [...name.normalize("NFC")].length;
  if (length <= 32 && !forbidden.test(name) && !/^[.-]|\.$/.test(name)) return true;
  message.value = `"${name}" 不能用:最长 32 个字符,不能有空格或看不见的字符,不能含 / \\ : * ? " < > | # ^ [ ] , ;,不能以 . 或 - 开头,也不能以 . 结尾。`;
  return false;
}

async function send(call: Promise<{ error?: { message?: string }; response: Response }>): Promise<boolean> {
  busy.value = true;
  message.value = "";
  const { error, response } = await call.finally(() => { busy.value = false; });
  if (!response.ok) {
    message.value = failure(error, response);
    return false;
  }
  emit("changed");
  return true;
}

async function sync(id: number): Promise<void> {
  syncing.value = { ...syncing.value, [id]: true };
  const next = { ...syncStatus.value };
  delete next[id];
  syncStatus.value = next;
  const { data, error, response } = await api.POST("/api/collections/{id}/feed/sync", {
    params: { path: { id } },
  }).finally(() => {
    syncing.value = { ...syncing.value, [id]: false };
  });
  if (!data) {
    syncStatus.value = { ...syncStatus.value, [id]: { ok: false, text: failure(error, response) } };
    emit("changed");
    return;
  }
  const text = data.baseline_seeded
    ? "已将当前视频记录为基线,之后新发布的视频才会自动入队。"
    : data.created.length > 0
      ? `发现并新入队 ${data.created.length} 条。`
      : "没有发现新视频。";
  syncStatus.value = { ...syncStatus.value, [id]: { ok: true, text } };
  emit("changed");
}

async function addDomain(): Promise<void> {
  const name = domainName.value.trim();
  if (valid(name) && await send(api.POST("/api/domains", { body: { name } }))) domainName.value = "";
}

async function addCollection(domainId: number): Promise<void> {
  const name = (collectionNames.value[domainId] ?? "").trim();
  if (valid(name) && await send(api.POST("/api/collections", { body: { domain_id: domainId, name } }))) {
    collectionNames.value[domainId] = "";
  }
}

async function remove(kind: "domains" | "collections", id: number, name: string): Promise<void> {
  if (!window.confirm(`删除${kind === "domains" ? "领域" : "集合"} ${name}?`)) return;
  const options = { params: { path: { id } } };
  await send(kind === "domains" ? api.DELETE("/api/domains/{id}", options) : api.DELETE("/api/collections/{id}", options));
}
</script>

<template>
  <div class="stack">
    <section class="card stack">
      <h2>已订阅来源</h2>
      <p v-if="!subscribed.length" class="empty">还没有已订阅的集合,在下方集合点"绑定订阅"即可添加。</p>
      <ul v-else class="sub-list">
        <li v-for="sub in subscribed" :key="sub.collection.id">
          <div class="grow">
            <div class="row">
              <span class="pill">{{ feedKindText[sub.feed.kind] }}</span>
              <b>{{ sub.domainName ? `${sub.domainName} / ${sub.collection.name}` : sub.collection.name }}</b>
              <span class="pill" :class="sub.feed.auto ? 'state-succeeded' : ''">
                {{ sub.feed.auto ? "自动追更" : "仅手动" }}
              </span>
            </div>
            <p class="meta">
              {{ sub.feed.last_checked ? `上次检查 ${shortTime(sub.feed.last_checked)}` : "尚未检查" }}
              <template v-if="sub.feed.auto"> · {{ sub.feed.translate === "auto" ? "自动翻译" : "不翻译" }}</template>
            </p>
            <p v-if="sub.feed.last_error" class="error">{{ sub.feed.last_error }}</p>
            <p v-if="syncStatus[sub.collection.id]" :class="syncStatus[sub.collection.id]?.ok ? 'ok' : 'error'">
              {{ syncStatus[sub.collection.id]?.text }}
            </p>
          </div>
          <div class="row">
            <button type="button" class="btn compact" :disabled="busy || syncing[sub.collection.id]" @click="sync(sub.collection.id)">
              {{ syncing[sub.collection.id] ? "检查中…" : "立即检查" }}
            </button>
            <a class="btn compact" :href="`/collections/${sub.collection.id}/feed`">管理 / 挑稿件</a>
          </div>
        </li>
      </ul>
    </section>

    <section class="card stack">
      <div>
        <header class="row">
          <h2 class="grow">领域与集合</h2>
          <a class="btn compact" href="/prompts">提示词</a>
        </header>
        <p class="meta">名字就是 Obsidian 里的文件夹名,领域名也是笔记的标签;可以用中文,建好后不能改名;领域下还有集合或任务、集合下还有任务时不能删除。每个领域可以在"领域要求"里给提示词追加要求。</p>
      </div>
      <form class="row" @submit.prevent="addDomain">
        <input v-model="domainName" class="grow" type="text" autocapitalize="off" autocomplete="off" placeholder="新领域,如 计算机系统结构" aria-label="新领域名字">
        <button class="btn primary" :disabled="busy || !domainName.trim()">新建领域</button>
      </form>
      <p v-if="message" class="error">{{ message }}</p>
      <p v-if="!domains.length" class="empty">还没有领域。</p>
      <article v-for="domain in domains" :key="domain.id" class="domain">
        <header class="row">
          <h3 class="grow">{{ domain.name }}</h3>
          <a class="btn compact" :href="`/domains/${domain.id}/prompts`">领域要求</a>
          <button type="button" class="btn compact danger-outline" :disabled="busy" @click="remove('domains', domain.id, domain.name)">删除领域</button>
        </header>
        <ul class="collections">
          <li v-for="item in props.collections.filter((c) => c.domain_id === domain.id)" :key="item.id" class="row">
            <span class="grow">{{ item.name }}</span>
            <a class="btn compact" :href="`/collections/${item.id}/feed`">{{ item.feed ? feedKindText[item.feed.kind] : "绑定订阅" }}</a>
            <button type="button" class="btn compact danger-outline" :disabled="busy" @click="remove('collections', item.id, item.name)">删除</button>
          </li>
        </ul>
        <form class="row" @submit.prevent="addCollection(domain.id)">
          <input v-model="collectionNames[domain.id]" class="grow" type="text" autocapitalize="off" autocomplete="off" placeholder="新集合" aria-label="新集合名字">
          <button class="btn" :disabled="busy || !collectionNames[domain.id]?.trim()">新建集合</button>
        </form>
      </article>
    </section>
  </div>
</template>
