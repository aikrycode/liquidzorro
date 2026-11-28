// A restart of Zorro in the middle of a trade, in two runs of this script.
//
// Run 1 opens a small ETH long with a stop held by the exchange and quits
// with the trade open. Zorro saves it in Data\HyperliquidRestartTest.trd.
// Run 2, in a new Zorro process, finds the trade resumed, checks the
// plugin still knows it, and closes it through Zorro's own exitLong. The
// close can only work if the plugin read its trade book back from disk:
// a new process knows nothing of the trade ids the last one handed out.
//
// zorrorun.py runs it as the stage "restart", which starts Zorro twice.
// The marker file says which run this is; a run 1 that never finished
// leaves no marker, so run 2 cannot start by mistake.

#define PERP_SYMBOL   "ETH-PERP"
#define MIN_BALANCE   600       // hard floor; abort rather than spend past this
#define TRADE_USD     15        // must clear the $10 minimum
#define STOP_PCT      0.10      // far enough that it cannot fire during the test
#define DUST_USD      1.0
#define MARKER        "Log\\HyperliquidRestart.txt"
#define AMOUNT_SCALE  (1./LotAmount)

#define CMD_SET_SYMBOL     132
#define CMD_SET_LEVERAGE   140
#define CMD_GET_POSITION   53
#define CMD_SET_ORDERTYPE  157
#define ORDERTYPE_IOC      1

int Passed, Failed, Step, Second;
var Opened;

void check(string Name, int Ok)
{
	if(Ok) {
		Passed++;
		printf("\n  PASS  %s", Name);
	} else {
		Failed++;
		printf("\n  FAIL  %s", Name);
	}
}

var heldLots() { return brokerCommand(CMD_GET_POSITION, SymbolTrade); }

var dustLots()
{
	var Price = priceClose(0);
	if(Price <= 0) return 0;
	return DUST_USD/Price*AMOUNT_SCALE;
}

void finish(string Why)
{
	printf("\n=== RESULT: %d passed, %d failed ===", Passed, Failed);
	quit(Why);
}

function run()
{
	var Price, Held;
	int Found;
	BarPeriod = 1;
	BarMode = 0;            // crypto trades through the weekend
	StartWeek = 10000;
	EndWeek = 72359;
	LookBack = 2;
	TickTime = 1000;
	set(LOGFILE);
	set(NFA|OFF);
	// Unlike the other tests, the trades are saved: resuming them is the test.
	SaveMode = SV_TRADES;
	Hedge = 0;

	if(!is(TRADEMODE)) {
		printf("\nThis test only runs in [Trade] mode.");
		quit(0);
		return;
	}
	if(is(INITRUN)) {
		assetList("AssetsHyperliquid");
		Second = file_date(MARKER) > 0;
		Step = 0;
	}
	asset(PERP_SYMBOL);
	if(is(INITRUN) || is(LOOKBACK)) return;
	Price = priceClose(0);
	if(Price <= 0) return;

	if(!Second) {
		// Run 1: open the trade and leave it open.
		if(Step == 0) {
			printf("\n=== Hyperliquid restart test, run 1 of 2 ===");
			check("No trade is open before the test", NumOpenTotal == 0 && abs(heldLots()) <= dustLots());
			if(Balance < MIN_BALANCE || Failed) { finish("Not starting"); return; }
			brokerCommand(CMD_SET_SYMBOL, SymbolTrade);
			brokerCommand(CMD_SET_LEVERAGE, 1);
			brokerCommand(CMD_SET_ORDERTYPE, ORDERTYPE_IOC);
			OrderLimit = 0;
			StopFactor = 1;           // the exchange holds the stop
			Stop = STOP_PCT*Price;
			Lots = ceil(TRADE_USD/Price*AMOUNT_SCALE);
			enterLong();
			Step = 1;
			return;
		}
		Opened = heldLots();
		check("The long is open on the exchange", Opened > dustLots());
		check("Zorro holds the trade", NumOpenTotal == 1);
		if(Failed) {
			exitLong();           // nothing to resume: do not leave it behind
			finish("Run 1 failed");
			return;
		}
		file_write(MARKER, strf("%.0f", Opened), 0);
		printf("\nQuitting with %.0f lots open; run 2 resumes them", Opened);
		finish("Run 1 complete");
		return;
	}

	// Run 2: a new Zorro process resumes the trade and closes it.
	if(Step == 0) {
		printf("\n=== Hyperliquid restart test, run 2 of 2 ===");
		Opened = atof(file_content(MARKER));
		file_delete(MARKER);
		Found = 0;
		for(open_trades) if(TradeIsLong && TradeLots > 0) Found++;
		check("Zorro resumed the open trade", NumOpenTotal == 1 && Found == 1);
		Held = heldLots();
		printf("\nPosition after the restart: %.0f lots (run 1 left %.0f)", Held, Opened);
		check("The position is still open on the exchange", abs(Held - Opened) <= dustLots());
		exitLong();
		Step = 1;
		return;
	}
	Held = heldLots();
	printf("\nPosition after exitLong: %.0f lots", Held);
	check("exitLong closes the resumed trade on the exchange", abs(Held) <= dustLots());
	check("Zorro retired the trade", NumOpenTotal == 0);
	finish("Restart test complete");
}
