unit MathHelpers;

interface

const
  DefaultScale = 2;

function DoubleValue(Value: Integer): Integer;

implementation

function DoubleValue(Value: Integer): Integer;
var
  ResultValue: Integer;
begin
  ResultValue := Value * DefaultScale;
  DoubleValue := ResultValue;
end;

end.
