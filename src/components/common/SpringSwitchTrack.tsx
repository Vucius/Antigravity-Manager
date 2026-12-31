import React from 'react';
import { motion, useReducedMotion } from 'framer-motion';
import { cn } from '../../utils/cn';

export interface SpringSwitchTrackProps {
    checked: boolean;
    disabled?: boolean;
    size?: 'xs' | 'sm';
    activeTrackClassName?: string;
    inactiveTrackClassName?: string;
    className?: string;
}

const THUMB_SPRING = {
    type: 'spring' as const,
    stiffness: 540,
    damping: 34,
    mass: 0.75,
};

/**
 * Pure visual spring-thumb switch track for embedding inside semantic `<button aria-pressed>`
 * or `<label>` controls without introducing nested interactive elements.
 */
export const SpringSwitchTrack: React.FC<SpringSwitchTrackProps> = ({
    checked,
    disabled = false,
    size = 'xs',
    activeTrackClassName = 'bg-amber-500 dark:bg-amber-400',
    inactiveTrackClassName = 'bg-gray-300 dark:bg-white/20',
    className,
}) => {
    const prefersReducedMotion = useReducedMotion();
    const isSm = size === 'sm';

    return (
        <span
            aria-hidden="true"
            className={cn(
                'relative inline-flex shrink-0 items-center rounded-full p-0.5 transition-colors duration-150',
                isSm ? 'h-5 w-9' : 'h-4 w-7',
                checked ? activeTrackClassName : inactiveTrackClassName,
                checked ? 'justify-end' : 'justify-start',
                disabled && 'opacity-50',
                className
            )}
        >
            <motion.span
                layout={!prefersReducedMotion}
                transition={prefersReducedMotion ? { duration: 0 } : THUMB_SPRING}
                className={cn(
                    'block rounded-full bg-white shadow-sm',
                    isSm ? 'h-4 w-4' : 'h-3 w-3'
                )}
            />
        </span>
    );
};

export default SpringSwitchTrack;
