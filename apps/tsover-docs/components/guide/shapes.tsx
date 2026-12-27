import type { OperandName, OperatorName } from '@/lib/chapters';

export function Shape({
  name,
  className,
}: {
  name: OperandName | OperatorName;
  className?: string;
}) {
  return (
    <img
      alt=""
      width={384}
      height={384}
      className={className}
      src={`${process.env.NEXT_PUBLIC_BASE_PATH}/glass/${name}.webp`}
    />
  );
}
