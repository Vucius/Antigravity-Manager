import { Link, useLocation } from 'react-router-dom';
import { NavigationDropdown } from './NavDropdowns';
import { isActive, getCurrentNavItem, isDouble11Active, type NavItem } from './constants';
import { useConfigStore } from '../../stores/useConfigStore';
import { ActivePill } from '../common/ActivePill';

interface NavMenuProps {
    navItems: NavItem[];
}

/**
 * 导航菜单组件 - 独立处理响应式
 * 
 * 响应式策略:
 * - ≥ 768px (md): 文字胶囊
 * - 640px - 768px: 图标胶囊 (Logo 显示文字)
 * - 480px - 640px: 图标胶囊 (Logo 隐藏文字)
 * - 375px - 480px: 图标+文字下拉
 * - < 375px: 图标下拉
 */
export function NavMenu({ navItems }: NavMenuProps) {
    const location = useLocation();
    const { isMenuItemHidden } = useConfigStore();

    // 过滤隐藏的菜单项
    const visibleNavItems = navItems.filter(item => !isMenuItemHidden(item.path));

    return (
        <>
            {/* 文字胶囊 (≥ 1200px) */}
            <nav aria-label="Primary" className="max-[1199px]:hidden flex items-center gap-0.5 bg-gray-100 dark:bg-base-200 rounded-full p-1">
                {visibleNavItems.map((item) => {
                    const isApiKeyFun = item.path === '/apikey-fun';
                    const showEventBadge = isApiKeyFun && isDouble11Active();
                    const active = isActive(location.pathname, item.path);

                    return (
                        <Link
                            key={item.path}
                            to={item.path}
                            draggable="false"
                            aria-current={active ? 'page' : undefined}
                            className={`
                                relative
                                ${showEventBadge ? 'pl-2 pr-1.5 xl:pl-2.5 xl:pr-1.5' : 'px-2 xl:px-2.5'}
                                py-2 
                                rounded-full 
                                text-[13px]
                                font-medium 
                                transition-colors 
                                whitespace-nowrap
                                inline-flex
                                items-center
                                gap-1.5
                                focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-blue-500
                                ${active
                                    ? 'text-white dark:text-gray-900'
                                    : 'text-gray-700 hover:text-gray-900 hover:bg-gray-200/80 dark:text-gray-400 dark:hover:text-base-content dark:hover:bg-base-100/80'
                                }
                            `}
                        >
                            {active && (
                                <ActivePill
                                    layoutId="nav-active-pill-text"
                                    className="rounded-full bg-gray-900 shadow-sm dark:bg-white"
                                />
                            )}
                            <span className="relative z-10">{item.label}</span>
                            {/* [TEMPORARY_EVENT: DOUBLE11_2026] 菜单栏微型活动标签 */}
                            {showEventBadge && (
                                <span className="relative z-10 inline-flex items-center justify-center px-1.5 py-0.5 text-[10px] font-bold rounded-md bg-[#ffe8cc] text-[#b45309] dark:bg-[#fff2cc] dark:text-[#934800] leading-none select-none tracking-tight shadow-[0_1px_2px_rgba(0,0,0,0.06)] border border-[#fed7aa]/70 dark:border-[#fde68a]/80">
                                    双11
                                </span>
                            )}
                        </Link>
                    );
                })}
            </nav>

            {/* 图标胶囊 (480px - 1199px) */}
            <nav aria-label="Primary icon navigation" className="max-[479px]:hidden min-[1200px]:hidden flex items-center gap-1 bg-gray-100 dark:bg-base-200 rounded-full p-1">
                {visibleNavItems.map((item) => {
                    const active = isActive(location.pathname, item.path);
                    return (
                        <Link
                            key={item.path}
                            to={item.path}
                            draggable="false"
                            aria-label={item.label}
                            aria-current={active ? 'page' : undefined}
                            className={`
                                relative
                                p-2
                                rounded-full
                                transition-colors
                                focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-blue-500
                                ${active
                                    ? 'text-white dark:text-gray-900'
                                    : 'text-gray-700 hover:text-gray-900 hover:bg-gray-200/80 dark:text-gray-400 dark:hover:text-base-content dark:hover:bg-base-100/80'
                                }
                            `}
                            title={item.label}
                        >
                            {active && (
                                <ActivePill
                                    layoutId="nav-active-pill-icon"
                                    className="rounded-full bg-gray-900 shadow-sm dark:bg-white"
                                />
                            )}
                            <item.icon className="relative z-10 w-5 h-5" aria-hidden="true" />
                        </Link>
                    );
                })}
            </nav>

            {/* 图标+文字下拉 (375px - 480px) */}
            <div className="max-[374px]:hidden min-[480px]:hidden block">
                <NavigationDropdown
                    navItems={visibleNavItems}
                    isActive={(path) => isActive(location.pathname, path)}
                    getCurrentNavItem={() => getCurrentNavItem(location.pathname, visibleNavItems)}
                    onNavigate={() => { }}
                    showLabel={true}
                />
            </div>

            {/* 图标下拉 (< 375px) */}
            <div className="min-[375px]:hidden">
                <NavigationDropdown
                    navItems={visibleNavItems}
                    isActive={(path) => isActive(location.pathname, path)}
                    getCurrentNavItem={() => getCurrentNavItem(location.pathname, visibleNavItems)}
                    onNavigate={() => { }}
                    showLabel={false}
                />
            </div>
        </>
    );
}
