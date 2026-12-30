import React from "react";

export const TuxIcon: React.FC<{ className?: string; size?: number }> = ({
  className = "",
  size = 16,
}) => (
  <svg
    width={size}
    height={size}
    viewBox="0 0 24 24"
    fill="none"
    stroke="currentColor"
    strokeWidth="1.75"
    strokeLinecap="round"
    strokeLinejoin="round"
    className={className}
    aria-hidden="true"
  >
    <path d="M12 3c-2.6 0-4.2 2-4.2 4.8 0 1.4.4 2.5.4 3.4 0 1.6-2 3.1-2 5.4 0 2.3 2.2 3.6 5.8 3.6s5.8-1.3 5.8-3.6c0-2.3-2-3.8-2-5.4 0-.9.4-2 .4-3.4C16.2 5 14.6 3 12 3Z" />
    <path d="M9.8 11.2c-.8 1.5-1.1 3.3-.6 4.9.5 1.3 1.5 2.1 2.8 2.1s2.3-.8 2.8-2.1c.5-1.6.2-3.4-.6-4.9" />
    <circle cx="10.4" cy="7.3" r="0.6" fill="currentColor" />
    <circle cx="13.6" cy="7.3" r="0.6" fill="currentColor" />
    <path d="M10.5 9.2 12 10.2l1.5-1" />
    <path d="M8 20.5c-1.1.3-2.2.2-2.6-.4-.3-.5.3-1.2 1.2-1.4" />
    <path d="M16 20.5c1.1.3 2.2.2 2.6-.4.3-.5-.3-1.2-1.2-1.4" />
  </svg>
);
