[out:csv(::id,start_date;false)];nwr[start_date](if:is_date(t["start_date"])&&date(t["start_date"])<date("1850"));out;
