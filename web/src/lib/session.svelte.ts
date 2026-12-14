import type { User } from './api/http.ts';

/** Filled by the (app) layout load; pages inside it can rely on `user`. */
export const session = $state<{ user: User | null; platform: boolean; twoStep: boolean; avatar: string | null }>({ user: null, platform: false, twoStep: false, avatar: null });

export const isAdmin = () => session.user?.role === 'admin';

/** Admins and operators may change things; viewers only look. */
export const canOperate = () => session.user !== null && session.user.role !== 'viewer';
