/// <reference types="vite/client" />

// 扩展本身不直接 import CSS（样式写在 SFC 的 <style> 里，由 Vite 抽出再注入），
// 但 `@echo-agent/panel` 的源码里有 `import 'katex/dist/katex.min.css'`。
// 类型检查会顺着依赖图看进去，没有这条声明就会报 TS2307；运行期这份 CSS 由
// 面板自己加载，扩展不需要（也不应该）为它做任何事。
declare module '*.css';
