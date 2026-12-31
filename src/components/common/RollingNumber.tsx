import React from 'react';
import { motion, useReducedMotion } from 'framer-motion';
import { cn } from '../../utils/cn';

const DIGITS = ['0', '1', '2', '3', '4', '5', '6', '7', '8', '9'] as const;
const ROLL_TRANSITION = {
    duration: 0.34,
    ease: [0.16, 1, 0.3, 1] as const,
};

interface DigitReelProps {
    digit: number;
}

const DigitReel: React.FC<DigitReelProps> = ({ digit }) => (
    <span
        className="relative inline-block h-[1em] overflow-hidden align-top leading-none"
        style={{ width: '1ch' }}
        aria-hidden="true"
    >
        <motion.span
            className="flex flex-col items-center leading-none will-change-transform"
            initial={false}
            animate={{ y: `${-digit * 10}%` }}
            transition={ROLL_TRANSITION}
        >
            {DIGITS.map((d) => (
                <span key={d} className="block h-[1em] leading-none">
                    {d}
                </span>
            ))}
        </motion.span>
    </span>
);

export interface RollingNumberProps {
    /** Formatted string or numeric value to animate digit-by-digit (e.g. `84`, `"12.4K"`, `"3.42"`). */
    value: string | number;
    /** Optional fixed prefix rendered outside digit reels (e.g. `"$"`). */
    prefix?: string;
    /** Optional fixed suffix anchored steady on the baseline (e.g. `"%"`). */
    suffix?: string;
    className?: string;
}

/**
 * NumberFlow-inspired per-digit vertical rolling counter built on Framer Motion.
 * - Keeps tabular-nums alignment so suffixes like `%` and prefixes like `$` never jitter.
 * - Degrades cleanly to plain text when `prefers-reduced-motion` is enabled.
 * - Preserves clean screen-reader output via `sr-only` text + `aria-hidden` visual reels.
 */
export const RollingNumber: React.FC<RollingNumberProps> = ({
    value,
    prefix = '',
    suffix = '',
    className,
}) => {
    const prefersReducedMotion = useReducedMotion();
    const formatted = String(value);
    const fullText = `${prefix}${formatted}${suffix}`;

    if (prefersReducedMotion) {
        return <span className={cn('tabular-nums', className)}>{fullText}</span>;
    }

    const chars = Array.from(formatted);
    const totalLen = chars.length;

    return (
        <span className={cn('inline-flex items-baseline tabular-nums leading-none', className)}>
            <span className="sr-only">{fullText}</span>
            {prefix && (
                <span aria-hidden="true" className="leading-none">
                    {prefix}
                </span>
            )}
            <span aria-hidden="true" className="inline-flex items-baseline leading-none">
                {chars.map((char, idx) => {
                    // Key digits from the right so units/tens/hundreds stay stable when magnitude changes.
                    const fromRight = totalLen - 1 - idx;
                    if (char >= '0' && char <= '9') {
                        return <DigitReel key={`d-${fromRight}`} digit={Number(char)} />;
                    }
                    return (
                        <span key={`s-${fromRight}-${char}`} className="leading-none">
                            {char}
                        </span>
                    );
                })}
            </span>
            {suffix && (
                <span aria-hidden="true" className="leading-none">
                    {suffix}
                </span>
            )}
        </span>
    );
};

export default RollingNumber;
