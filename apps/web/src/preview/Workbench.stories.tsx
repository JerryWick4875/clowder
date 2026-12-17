import { Workbench } from './Workbench'
import { deploy, notes } from './scenarios'

export default { title: '工作台', parameters: { workbench: true } }
export const Overview = () => <Workbench />
Overview.storyName = '会话与文件'
export const Chat = () => <Workbench initial={notes} files={false} />
Chat.storyName = '专注对话'
export const Review = () => <Workbench initial={deploy} />
Review.storyName = '部署检查'
