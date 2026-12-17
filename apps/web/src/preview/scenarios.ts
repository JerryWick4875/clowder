export interface Scenario {
  title: string
  prompt: string
  reply: string
  file: string
  files: Record<string, string>
  command?: string
}

export const network: Scenario = {
  title: '家庭网络排查',
  prompt: '晚上看视频总是卡顿。帮我检查一下代理配置，先不要改动。',
  reply:
    '已读取 **config.yaml**。当前策略组使用 `自动选择`，每 5 分钟检测一次节点。\n\n建议先测一下到网关的延迟，确认问题是否出在局域网内。',
  file: 'config.yaml',
  command: 'ping -c 4 192.0.2.1',
  files: {
    'config.yaml':
      '# 家庭网络 · 示例\nmode: rule\nmixed-port: 7890\nallow-lan: false\n\nproxy-groups:\n  - name: 自动选择\n    type: url-test\n    interval: 300\n    tolerance: 50',
    'routes.yaml': 'rules:\n  - MATCH,自动选择',
    'README.md': '# 网络配置\n\n配置修改前请保留原始版本。',
  },
}
export const deploy: Scenario = {
  title: '部署检查',
  prompt: '整理发布前的检查项。',
  reply: '检查清单已整理。\n\n- 核对服务版本\n- 运行冒烟测试\n- 查看最近的错误日志',
  file: 'release.md',
  files: {
    'release.md': '# 发布清单\n\n- 版本\n- 测试\n- 日志',
    'services.yaml': 'services:\n  web: local',
  },
}
export const notes: Scenario = {
  title: '工作台调研笔记',
  prompt: '把组件调研的结论放到一起。',
  reply:
    '**组件选型**\n\n1. 用真实数据长度检查菜单。\n2. 用键盘复核焦点顺序。\n3. 比较同一布局的两种密度。',
  file: 'notes.md',
  files: { 'notes.md': '# 界面调研\n\n键盘、密度与可访问性。' },
}
