program PascalDemo;

uses MathHelpers;

type
  TPoint = record
    X: Integer;
    Y: Integer;
  end;

var
  GlobalCount: Integer;

function SumPoint(P: TPoint): Integer;
var
  LocalSum: Integer;
begin
  LocalSum := P.X + P.Y;
  SumPoint := DoubleValue(LocalSum);
end;

begin
  GlobalCount := 1;
end.
