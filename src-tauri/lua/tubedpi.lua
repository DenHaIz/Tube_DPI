-- Tube DPI: ручная смена стратегии без перезапуска winws2 (во время игр с античитом WinDivert заново не
-- открывается). winws2 запущен со сборкой совместимых стратегий: инструкции каждой помечены strategy=N.
-- tubedpi_select выполняет только инструкции выбранной стратегии; номер берётся из файла
-- tubedpi-strategy.txt в рабочей папке winws2 (её пишет только служба), не чаще раза в секунду.
-- Стратегия 1 — та, с которой winws2 запущен: без файла всё работает как обычный запуск.

local tubedpi_n = 1
local tubedpi_checked = -1

local function tubedpi_current()
	local now = os.time()
	if now ~= tubedpi_checked then
		tubedpi_checked = now
		local f = io.open("tubedpi-strategy.txt", "r")
		if f then
			local n = tonumber(f:read("*l"))
			f:close()
			if n and n >= 1 and n == math.floor(n) then
				if n ~= tubedpi_n then
					DLOG("tubedpi_select: strategy "..n)
				end
				tubedpi_n = n
			end
		end
	end
	return tubedpi_n
end

function tubedpi_select(ctx, desync)
	orchestrate(ctx, desync)
	local n = tubedpi_current()
	local verdict = VERDICT_PASS
	while true do
		local instance = plan_instance_pop(desync)
		if not instance then break end
		if tonumber(instance.arg.strategy) == n then
			verdict = plan_instance_execute(desync, verdict, instance)
		end
	end
	return verdict
end
