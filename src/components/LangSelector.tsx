import { Select, SelectContent, SelectItem, SelectTrigger, SelectValue } from "@/components/ui/select";

type Props = {
  id: "from" | "to";
  value: string;
  onChange: (v: string) => void;
};

export function LangSelector({ id, value, onChange }: Props) {
  return (
    <div className="flex items-center justify-between gap-2">
      <label className="text-sm text-muted-foreground min-w-[3rem]">
        {id === "from" ? "翻訳元" : "翻訳先"}
      </label>
      <Select value={value} onValueChange={(v) => onChange(v)}>
        <SelectTrigger
          className="w-[220px]"
          aria-label={id === "from" ? "翻訳元の言語" : "翻訳先の言語"}
        >
          <SelectValue placeholder="言語を選択" />
        </SelectTrigger>
        <SelectContent>
          <SelectItem value="en">English</SelectItem>
          <SelectItem value="ja">Japanese</SelectItem>
          <SelectItem value="zh">Chinese</SelectItem>
        </SelectContent>
      </Select>
    </div>
  );
}
