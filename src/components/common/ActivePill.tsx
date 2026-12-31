import React from 'react';
import { motion, useReducedMotion } from 'framer-motion';
import { cn } from '../../utils/cn';

const PILL_SPRING = {
    type: 'spring' as const,
    stiffness: 480,
    damping: 36,
    mass: 0.8,
};

export interface ActivePillProps {
    layoutId: string;
    className?: string;
}

/**
 * Shared-element spring indicator backdrop for segmented controls and pill navbars.
 * Automatically collapses spatial travel under `prefers-reduced-motion`.
 */
export const ActivePill: React.FC<ActivePillProps> = ({ layoutId, className }) => {
    const prefersReducedMotion = useReducedMotion();

    return (
        <motion.span
            layoutId={prefersReducedMotion ? undefined : layoutId}
            aria-hidden="true"
            transition={prefersReducedMotion ? { duration: 0.1 } : PILL_SPRING}
            className={cn('pointer-events-none absolute inset-0', className)}
        />
    );
};

export default ActivePill;
