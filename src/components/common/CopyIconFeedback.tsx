import React from 'react';
import { AnimatePresence, motion, useReducedMotion } from 'framer-motion';
import { Check, Copy } from 'lucide-react';
import { cn } from '../../utils/cn';

export interface CopyIconFeedbackProps {
    copied: boolean;
    /** Optional custom idle icon (defaults to lucide `Copy`). */
    idleIcon?: React.ReactNode;
    size?: number;
    className?: string;
    copiedClassName?: string;
}

const SWAP_TRANSITION = {
    duration: 0.14,
    ease: [0.16, 1, 0.3, 1] as const,
};

/**
 * Compact copy -> check icon swap with crisp scale/opacity confirmation.
 * Designed to drop directly inside existing buttons without altering their layout.
 */
export const CopyIconFeedback: React.FC<CopyIconFeedbackProps> = ({
    copied,
    idleIcon,
    size = 14,
    className,
    copiedClassName = 'text-emerald-500 dark:text-emerald-400',
}) => {
    const prefersReducedMotion = useReducedMotion();

    return (
        <span
            className="relative inline-flex items-center justify-center shrink-0"
            style={{ width: size, height: size }}
            aria-hidden="true"
        >
            <AnimatePresence mode="wait" initial={false}>
                {copied ? (
                    <motion.span
                        key="copied"
                        initial={prefersReducedMotion ? { opacity: 0 } : { opacity: 0, scale: 0.65 }}
                        animate={prefersReducedMotion ? { opacity: 1 } : { opacity: 1, scale: 1 }}
                        exit={prefersReducedMotion ? { opacity: 0 } : { opacity: 0, scale: 0.7 }}
                        transition={SWAP_TRANSITION}
                        className={cn('inline-flex items-center justify-center', copiedClassName)}
                    >
                        <Check style={{ width: size, height: size }} strokeWidth={2.5} />
                    </motion.span>
                ) : (
                    <motion.span
                        key="idle"
                        initial={prefersReducedMotion ? { opacity: 0 } : { opacity: 0, scale: 0.75 }}
                        animate={prefersReducedMotion ? { opacity: 1 } : { opacity: 1, scale: 1 }}
                        exit={prefersReducedMotion ? { opacity: 0 } : { opacity: 0, scale: 0.75 }}
                        transition={SWAP_TRANSITION}
                        className={cn('inline-flex items-center justify-center', className)}
                    >
                        {idleIcon ?? <Copy style={{ width: size, height: size }} />}
                    </motion.span>
                )}
            </AnimatePresence>
        </span>
    );
};

export default CopyIconFeedback;
