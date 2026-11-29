//! 从 git 状态卡跳「提交图」主区视图时要带过去的目录。
//!
//! 为什么不用 URL / 壳的 store：一次跳转的意图只活几毫秒（点按钮 → 壳切视图
//! → 目标组件 setup），它不属于任何一方的持久状态。放模块里的一个单槽变量
//! 足够，也不会在刷新后留下过期目录（`take` 取一次即清）。
//!
//! `gitGraphIntentRevision` 是给"已经停在提交图视图、又去点另一张卡的「图」"
//! 这条路径用的：`setMainView` 切到同一个 id 不会重建组件，只有版本号变化
//! 才能让它重新取意图。代价是多一个全局 ref，但它只增不减、不持有目录内容。

import { ref } from 'vue';

let intent: string | null = null;

/** 意图版本号（`setGitGraphIntent` 每次 +1；组件据此重新取）。 */
export const gitGraphIntentRevision = ref(0);

/** 记录"从卡上点进来时想看的目录"。 */
export function setGitGraphIntent(directory: string): void {
  intent = directory;
  gitGraphIntentRevision.value += 1;
}

/** 取走意图（取一次即清空：避免下一次从顶栏切进来还跳到旧目录）。 */
export function takeGitGraphIntent(): string | null {
  const value = intent;
  intent = null;
  return value;
}

/** 测试隔离：清空未消费的意图。 */
export function resetGitGraphIntentForTest(): void {
  intent = null;
}
