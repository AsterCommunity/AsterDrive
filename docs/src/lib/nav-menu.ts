/** 顶部导航数据。站内链接与 Astro 的 directory + trailingSlash 路由保持一致。 */
export type NavItem = { label: string; link: string }
export type NavEntry = NavItem | { label: string; items: NavItem[] }

const zhNav: NavEntry[] = [
	{ label: '首页', link: '/' },
	{
		label: '开始',
		items: [
			{ label: '快速开始', link: '/start/quick-trial/' },
			{ label: '选择部署方式', link: '/start/choose-deployment/' },
			{ label: '首次启动与第一个管理员', link: '/start/first-admin/' }
		]
	},
	{
		label: '使用',
		items: [
			{ label: '使用 AsterDrive', link: '/using/' },
			{ label: '文件与整理', link: '/using/files/' },
			{ label: '分享与公开访问', link: '/using/sharing/' },
			{ label: '上传与大文件', link: '/using/upload-download/' },
			{ label: 'WebDAV', link: '/using/webdav/' }
		]
	},
	{
		label: '管理',
		items: [
			{ label: '管理后台', link: '/admin/' },
			{ label: '配置总览', link: '/reference/config/' },
			{ label: '存储策略与策略组', link: '/admin/storage-policies/' },
			{ label: '存储后端', link: '/admin/storage-backends/' },
			{ label: '远程节点', link: '/admin/follower-nodes/' }
		]
	},
	{
		label: '运维',
		items: [
			{ label: '部署概览', link: '/deploy/' },
			{ label: 'Docker', link: '/deploy/docker/' },
			{ label: '反向代理', link: '/deploy/reverse-proxy/' },
			{ label: '备份恢复', link: '/ops/backup/' },
			{ label: '故障排查', link: '/ops/troubleshooting/' }
		]
	},
	{ label: '开发者', link: '/developer/' }
]

const enNav: NavEntry[] = [
	{ label: 'Home', link: '/en/' },
	{
		label: 'Start',
		items: [
			{ label: 'Quick Start', link: '/en/start/quick-trial/' },
			{ label: 'Choose Deployment', link: '/en/start/choose-deployment/' },
			{ label: 'First Start and First Admin', link: '/en/start/first-admin/' }
		]
	},
	{
		label: 'Use',
		items: [
			{ label: 'Using AsterDrive', link: '/en/using/' },
			{ label: 'Files and Organization', link: '/en/using/files/' },
			{ label: 'Sharing and Public Access', link: '/en/using/sharing/' },
			{ label: 'Uploads and Large Files', link: '/en/using/upload-download/' },
			{ label: 'WebDAV', link: '/en/using/webdav/' }
		]
	},
	{
		label: 'Admin',
		items: [
			{ label: 'Admin Console', link: '/en/admin/' },
			{ label: 'Configuration Overview', link: '/en/reference/config/' },
			{ label: 'Storage Policies and Policy Groups', link: '/en/admin/storage-policies/' },
			{ label: 'Storage Backends', link: '/en/admin/storage-backends/' },
			{ label: 'Follower Nodes', link: '/en/admin/follower-nodes/' }
		]
	},
	{
		label: 'Operations',
		items: [
			{ label: 'Deployment Overview', link: '/en/deploy/' },
			{ label: 'Docker', link: '/en/deploy/docker/' },
			{ label: 'Reverse Proxy', link: '/en/deploy/reverse-proxy/' },
			{ label: 'Backup and Restore', link: '/en/ops/backup/' },
			{ label: 'Troubleshooting', link: '/en/ops/troubleshooting/' }
		]
	},
	{ label: 'Developer', link: '/developer/en/' }
]

export function getNav(locale: string | undefined): NavEntry[] {
	return locale === 'en' ? enNav : zhNav
}

/** 把链接规范成可比较的路径形式。 */
function normalize(path: string): string {
	return path.length > 1 ? path.replace(/\/+$/, '') : path
}

/** 当前页面是否命中该链接。 */
export function isActiveLink(currentPath: string, link: string): boolean {
	return normalize(currentPath) === normalize(link)
}
