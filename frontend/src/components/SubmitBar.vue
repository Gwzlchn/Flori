<script setup lang="ts">
import { computed, ref, watch } from "vue";

import { aiToolList, aiToolText, api, failure, type Schemas } from "../client";

const props = defineProps<{
  domains: Schemas["Domain"][];
  collections: Schemas["Collection"][];
  defaultTool?: Schemas["AiTool"] | undefined;
  defaultTranslateTool?: Schemas["AiTool"] | undefined;
  defaultTranscribeTool?: Schemas["AiTool"] | undefined;
}>();
const emit = defineEmits<{ submitted: [] }>();

const url = ref("");
const domainId = ref<number>();
const collectionId = ref<number | null>(null);
const translate = ref<Schemas["TranslateMode"]>("auto");
const aiTool = ref<Schemas["AiTool"] | "">("");
const translateTool = ref<Schemas["AiTool"] | "">("");
const transcribeTool = ref<Schemas["AiTool"] | "">("");
const busy = ref(false);
const message = ref("");
const createdId = ref<number>();
const existingId = ref<number>();

const choices = computed(() => props.collections.filter((item) => item.domain_id === domainId.value));
const defaultLabel = computed(() => (props.defaultTool ? `笔记: 默认(${aiToolText[props.defaultTool]})` : "笔记: 默认"));
const defaultTranslateLabel = computed(() => (props.defaultTranslateTool ? `翻译: 默认(${aiToolText[props.defaultTranslateTool]})` : "翻译: 默认"));
const defaultTranscribeLabel = computed(() => (props.defaultTranscribeTool ? `转写: 默认(${aiToolText[props.defaultTranscribeTool]})` : "转写: 默认"));

watch(() => props.domains, (list) => {
  if (!list.some((item) => item.id === domainId.value)) domainId.value = list[0]?.id;
}, { immediate: true });
watch(domainId, () => { collectionId.value = null; });

async function submit(): Promise<void> {
  const link = url.value.trim();
  if (!link || domainId.value === undefined) return;
  busy.value = true;
  message.value = "";
  createdId.value = undefined;
  existingId.value = undefined;
  const body: Schemas["SubmitJob"] = {
    url: link,
    domain_id: domainId.value,
    collection_id: collectionId.value,
    translate: translate.value,
    ...(aiTool.value ? { ai_tool: aiTool.value } : {}),
    ...(translate.value !== "off" && translateTool.value ? { translate_tool: translateTool.value } : {}),
    ...(transcribeTool.value ? { transcribe_tool: transcribeTool.value } : {}),
  };
  const { data, error, response } = await api.POST("/api/jobs", { body }).finally(() => { busy.value = false; });
  if (data) {
    url.value = "";
    createdId.value = data.id;
    emit("submitted");
    return;
  }
  message.value = failure(error, response);
  existingId.value = error?.job_id ?? undefined;
}
</script>

<template>
  <form class="card submit" @submit.prevent="submit">
    <input v-model="url" class="grow" type="text" inputmode="url" autocomplete="off" placeholder="粘贴 B站、YouTube 或 arXiv 链接,也可以填 arXiv 编号" aria-label="链接">
    <div class="row">
      <select v-model="domainId" aria-label="领域">
        <option v-for="item in domains" :key="item.id" :value="item.id">{{ item.name }}</option>
      </select>
      <select v-model="collectionId" aria-label="集合">
        <option :value="null">不放进集合</option>
        <option v-for="item in choices" :key="item.id" :value="item.id">{{ item.name }}</option>
      </select>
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
      <button class="btn primary" :disabled="busy || !url.trim() || domainId === undefined">{{ busy ? "投递中" : "投递" }}</button>
    </div>
    <p v-if="!domains.length" class="meta">还没有领域,先去<a href="/taxonomy">领域与订阅</a>建一个。</p>
    <p v-if="createdId" class="ok">已投递,<a :href="`/jobs/${createdId}`">查看任务 #{{ createdId }}</a></p>
    <p v-if="message" class="error">
      {{ message }}<a v-if="existingId" :href="`/jobs/${existingId}`">,打开已有任务 #{{ existingId }}</a>
    </p>
  </form>
</template>
