<script setup lang="ts">
import type { WorkspaceSessionInfo } from '@echo-agent/panel';
import WorkspaceFileBrowser from './WorkspaceFileBrowser.vue';

defineProps<{ session: WorkspaceSessionInfo; teamId: string | null }>();
</script>

<template>
  <div class="rail-files">
    <WorkspaceFileBrowser :session="session" :team-id="teamId" />
  </div>
</template>

<style scoped>
.rail-files { display: flex; flex-direction: column; min-height: 0; height: 100%; }
</style>
